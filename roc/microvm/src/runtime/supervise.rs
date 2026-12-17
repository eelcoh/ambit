//! The supervisor: the task's process, from `start` until the guest stops.
//!
//! 1. Waits on `exec.fifo` until `start`.
//! 2. Joins the task's network namespace (or stays in the new one `create` made) and connects a tap to the pod's interface.
//! 3. Runs Firecracker in the foreground (API socket, stdin piped, dies with the supervisor),
//!    configures the VM through the API, puts the guest's settings into MMDS v2 and starts it.
//! 4. Copies the guest's console to its stdout (the task's log) and reads it: on the "secrets
//!    loaded" line, or after a timeout, it clears MMDS.
//! 5. On the first SIGTERM it writes the shutdown line to Firecracker's stdin (the guest's
//!    serial input): the guest drains and exits. The orchestrator's grace period applies; a
//!    second SIGTERM, or any other signal, stops Firecracker at once (SIGTERM, then SIGKILL
//!    after 5 s). SIGKILL ends the supervisor, and Firecracker with it.
//! 6. Exits with the guest's own status from the console report (punk ADR 0020, "guest exit
//!    status"), 128 + signal when stopped without one, or 1.
//!
//! No setting value is written to disk, to the state directory, to a log, to Firecracker's
//! command line or to its configuration: they go to Firecracker only in the `PUT /mmds` body.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::bundle::{Bundle, Env, Image, read_json};
use super::console::{Console, SHUTDOWN_LOG};
use super::firecracker::{Api, wait_for_socket};
use super::{Host, host_settings, net};
use crate::contract::{SECRETS_URL, SECRETS_URL_ENV, SHUTDOWN};

/// Signals received but not yet handled (a bit per signal number below 32).
static SIGNALS: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: libc::c_int) {
    if (0..32).contains(&signal) {
        SIGNALS.fetch_or(1 << signal, Ordering::SeqCst);
    }
}

fn take_signals() -> Vec<i32> {
    let bits = SIGNALS.swap(0, Ordering::SeqCst);
    // TERM first, so a TERM and another signal at once still count as a second signal.
    let mut signals: Vec<i32> = (0..32).filter(|s| bits & (1 << s) != 0).collect();
    signals.sort_by_key(|s| *s != libc::SIGTERM);
    signals
}

pub fn supervise(dir: &Path) -> i32 {
    // Wait for `start`: opening the FIFO's write end blocks until it opens the read end.
    let fifo = dir.join("exec.fifo");
    match OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open(&fifo)
    {
        Ok(mut file) => {
            let _ = fs::remove_file(&fifo);
            let _ = file.write_all(b"0");
        }
        Err(e) => {
            eprintln!("punk-microvm: exec.fifo: {e}");
            return 1;
        }
    }
    for signal in [
        libc::SIGTERM,
        libc::SIGINT,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGUSR1,
        libc::SIGUSR2,
    ] {
        // SAFETY: the handler only updates an atomic.
        unsafe { libc::signal(signal, on_signal as *const () as libc::sighandler_t) };
    }
    let verdict = match boot(dir) {
        Ok(vm) => vm.run(),
        Err(message) => {
            eprintln!("punk-microvm: {message}");
            json!({"kind": "vmm-failed", "status": 1, "error": message})
        }
    };
    let _ = fs::write(dir.join("verdict.json"), verdict.to_string());
    eprintln!("punk-microvm: {verdict}");
    verdict["status"].as_i64().unwrap_or(1) as i32
}

struct Vm {
    child: Child,
    stdin: Option<ChildStdin>,
    socket: PathBuf,
    log: PathBuf,
    console: Arc<Mutex<Console>>,
    reader: std::thread::JoinHandle<()>,
    clear_mmds: Option<Instant>,
}

fn boot(dir: &Path) -> Result<Vm, String> {
    let record = read_json(&dir.join("state.json"), 1024 * 1024)?;
    let bundle_dir = PathBuf::from(record["bundle"].as_str().unwrap_or_default());
    let bundle = Bundle::open(&bundle_dir)?;
    let image = bundle.image()?;
    if Some(u64::from(image.contract)) != record["contract"].as_u64() {
        return Err("the image changed between create and start".into());
    }
    let env = bundle.env(&image)?;
    for name in &env.dropped {
        eprintln!("punk-microvm: dropped environment variable {name} (not a setting of the image)");
    }
    let host = host_settings()?;
    let dns = bundle.dns_servers();
    if let Some(path) = bundle.network_namespace()? {
        join_netns(&path)?;
    }
    let pod = net::pod_interface()?;
    net::connect_tap(&pod)?;
    eprintln!(
        "punk-microvm: guest network {}/{} via {} on {}",
        pod.ip, pod.prefix, pod.gateway, pod.iface
    );

    let socket = dir.join("api.sock");
    let log = dir.join("firecracker.log");
    let _ = fs::remove_file(&socket);
    fs::write(&log, "").map_err(|e| format!("{}: {e}", log.display()))?;
    let mut command = Command::new(&host.firecracker);
    command
        .arg("--api-sock")
        .arg(&socket)
        .arg("--log-path")
        .arg(&log)
        .args(["--level", "Info"])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    // SAFETY: prctl in the child before exec; Firecracker dies with the supervisor.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| format!("{}: {e}", host.firecracker.display()))?;
    eprintln!("punk-microvm: Firecracker started, pid {}", child.id());
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let console = Arc::new(Mutex::new(Console::default()));
    let reader = {
        let console = Arc::clone(&console);
        let mut serial = BufReader::new(stdout.ok_or("Firecracker: no stdout")?);
        std::thread::spawn(move || {
            let mut out = std::io::stdout();
            loop {
                let chunk = match serial.fill_buf() {
                    Ok([]) | Err(_) => break,
                    Ok(chunk) => chunk.to_vec(),
                };
                serial.consume(chunk.len());
                let _ = out.write_all(&chunk);
                let _ = out.flush();
                console
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .feed(&chunk);
            }
        })
    };
    let mut vm = Vm {
        child,
        stdin,
        socket,
        log,
        console,
        reader,
        clear_mmds: None,
    };
    if let Err(e) = vm.configure(&host, &image, &pod, &dns, &env) {
        let _ = vm.child.kill();
        let _ = vm.child.wait();
        return Err(e);
    }
    if !env.settings.is_empty() {
        vm.clear_mmds = Some(Instant::now() + Duration::from_secs(host.secrets_timeout_secs));
    }
    Ok(vm)
}

fn join_netns(path: &Path) -> Result<(), String> {
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // SAFETY: setns(2) on an open namespace file; the supervisor has no other threads yet.
    if unsafe { libc::setns(file.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(format!(
            "joining {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// The kernel command line: static network, DNS, and only the [`BOOT_ENV`] variables.
///
/// [`BOOT_ENV`]: crate::contract::BOOT_ENV
fn boot_args(pod: &net::PodNet, dns: &[std::net::Ipv4Addr], env: &Env) -> String {
    let mut args = vec![
        "-ip".to_owned(),
        pod.ip.to_string(),
        "-mask".to_owned(),
        pod.mask().to_string(),
        "-gateway".to_owned(),
        pod.gateway.to_string(),
    ];
    for (i, server) in dns.iter().enumerate() {
        args.push(format!("env=HERMIT_DNS{}={server}", i + 1));
    }
    for (name, value) in &env.boot {
        args.push(format!("env={name}={value}"));
    }
    if !env.settings.is_empty() {
        args.push(format!("env={SECRETS_URL_ENV}={SECRETS_URL}"));
    }
    args.join(" ")
}

/// The MMDS document: the settings bundle as one string leaf, which MMDS v2 serves as-is at
/// [`SECRETS_URL`]'s path.
fn mmds_document(env: &Env) -> Value {
    let bundle = serde_json::to_string(&env.settings).unwrap_or_default();
    json!({"punk": {"secrets": bundle}})
}

impl Vm {
    fn configure(
        &self,
        host: &Host,
        image: &Image,
        pod: &net::PodNet,
        dns: &[std::net::Ipv4Addr],
        env: &Env,
    ) -> Result<(), String> {
        wait_for_socket(&self.socket, Duration::from_secs(5))?;
        let api = Api::new(&self.socket);
        api.put(
            "/machine-config",
            &json!({"vcpu_count": host.vcpus, "mem_size_mib": host.memory_mib, "smt": false}),
        )?;
        api.put(
            "/boot-source",
            &json!({
                "kernel_image_path": image.loader,
                "initrd_path": image.guest,
                "boot_args": boot_args(pod, dns, env),
            }),
        )?;
        api.put(
            "/network-interfaces/eth0",
            &json!({"iface_id": "eth0", "host_dev_name": net::TAP, "guest_mac": pod.mac}),
        )?;
        if !env.settings.is_empty() {
            api.put(
                "/mmds/config",
                &json!({"version": "V2", "network_interfaces": ["eth0"]}),
            )?;
            api.put("/mmds", &mmds_document(env))?;
        }
        api.put("/actions", &json!({"action_type": "InstanceStart"}))
    }

    fn clear_mmds_when_due(&mut self) {
        let Some(deadline) = self.clear_mmds else {
            return;
        };
        let loaded = self
            .console
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .secrets_loaded;
        if !loaded && Instant::now() < deadline {
            return;
        }
        self.clear_mmds = None;
        match Api::new(&self.socket).put("/mmds", &json!({})) {
            Ok(()) => eprintln!(
                "punk-microvm: settings cleared from MMDS ({})",
                if loaded {
                    "guest loaded them"
                } else {
                    "timeout"
                }
            ),
            Err(e) => eprintln!("punk-microvm: clearing MMDS: {e}"),
        }
    }

    fn run(mut self) -> Value {
        let mut graceful = false;
        let mut stopping: Option<(i32, Instant)> = None;
        let vm_status = loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                break status;
            }
            self.clear_mmds_when_due();
            for signal in take_signals() {
                if stopping.is_some() {
                    break;
                }
                if signal == libc::SIGTERM && !graceful && self.stdin.is_some() {
                    graceful = true;
                    eprintln!("punk-microvm: SIGTERM: asking the guest to stop");
                    let line = format!("{SHUTDOWN}\n");
                    if let Some(stdin) = self.stdin.as_mut()
                        && stdin
                            .write_all(line.as_bytes())
                            .and_then(|()| stdin.flush())
                            .is_ok()
                    {
                        continue;
                    }
                }
                eprintln!("punk-microvm: signal {signal}: stopping the microVM");
                // SAFETY: plain kill(2) on our child.
                unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
                stopping = Some((signal, Instant::now()));
            }
            if let Some((_, since)) = stopping
                && since.elapsed() > Duration::from_secs(5)
            {
                let _ = self.child.kill();
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = self.reader.join();
        let mut console = self
            .console
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        console.finish();
        let log_text = fs::read_to_string(&self.log).unwrap_or_default();
        let signal = stopping
            .map(|(s, _)| s)
            .or(graceful.then_some(libc::SIGTERM));
        let mut verdict = match (console.status(&log_text), signal) {
            (Some(guest), _) => json!({
                "kind": "exit",
                "guest_status": guest,
                "status": guest.rem_euclid(256),
            }),
            (None, Some(signal)) => {
                json!({"kind": "stopped", "signal": signal, "status": 128 + signal})
            }
            (None, None) if console.wrote || log_text.contains(SHUTDOWN_LOG) => {
                json!({"kind": "guest-failed", "status": 1})
            }
            (None, None) => json!({"kind": "vmm-failed", "status": 1}),
        };
        verdict["graceful"] = json!(graceful);
        verdict["firecracker_status"] = json!(vm_status.code());
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::net::Ipv4Addr;

    fn pod() -> net::PodNet {
        net::PodNet {
            iface: "eth0".into(),
            ip: Ipv4Addr::new(10, 88, 0, 7),
            prefix: 16,
            gateway: Ipv4Addr::new(10, 88, 0, 1),
            mac: "02:00:00:00:00:07".into(),
            mtu: 1500,
        }
    }

    #[test]
    fn boot_arguments_hold_no_setting() {
        let env = Env {
            boot: vec![("PORT".into(), "8080".into())],
            settings: BTreeMap::from([("DATABASE_URL".into(), "postgres://marker-7f3a@db".into())]),
            dropped: vec!["PATH".into()],
        };
        let args = boot_args(&pod(), &[Ipv4Addr::new(10, 96, 0, 10)], &env);
        assert_eq!(
            args,
            "-ip 10.88.0.7 -mask 255.255.0.0 -gateway 10.88.0.1 env=HERMIT_DNS1=10.96.0.10 \
             env=PORT=8080 env=PUNK_SECRETS_URL=http://169.254.169.254/punk/secrets"
        );
        let doc = mmds_document(&env);
        let bundle: BTreeMap<String, String> =
            serde_json::from_str(doc["punk"]["secrets"].as_str().unwrap()).unwrap();
        assert_eq!(bundle["DATABASE_URL"], "postgres://marker-7f3a@db");
    }

    #[test]
    fn without_settings_there_is_no_secrets_url() {
        let args = boot_args(&pod(), &[], &Env::default());
        assert!(!args.contains(SECRETS_URL_ENV));
    }
}
