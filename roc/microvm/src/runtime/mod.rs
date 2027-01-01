//! The OCI runtime in the app binary (punk ADR 0020, amendment "one runtime in the app
//! binary"): the subset of runc's command line that `containerd-shim-runc-v2` calls when its
//! `BinaryName` points at this binary, booting the image's Hermit guest under Firecracker.
//!
//! A server's `main` calls [`dispatch`] first: when the arguments are a runtime call it runs it
//! and returns the exit status, otherwise the program goes on as the app. The node's
//! `libexec/punk-microvm` is the same code with no app.
//!
//! - Verbs: `create`, `start`, `state`, `kill`, `delete`, with runc's global flags `--root`,
//!   `--log`, `--log-format`. Unknown verbs and flags, a terminal and `--preserve-fds` are
//!   logged and refused. Every call is appended to `<root>/punk-microvm-calls.log` (arguments
//!   only, never the environment).
//! - `create` checks the bundle (image contract, environment, network namespace), then starts
//!   the supervisor (this binary, `__supervise`, in a new network namespace when the bundle
//!   asks for one, as runc does) and writes its pid to `--pid-file`. The
//!   supervisor is the task's process: see [`supervise`].
//! - Host settings come from `punk-microvm-host.json` next to this binary, never from the
//!   image: `firecracker` (path, default `firecracker` next to this binary), `vcpus` (1),
//!   `memory_mib` (256), `secrets_timeout_secs` (30).

mod bundle;
mod console;
mod firecracker;
mod net;
mod supervise;

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use bundle::Bundle;

const DEFAULT_ROOT: &str = "/run/punk-microvm";
const VERBS: &[&str] = &["create", "start", "state", "kill", "delete"];
const SUPERVISE: &str = "__supervise";

/// Runs a runtime call when the program's arguments are one, and returns its exit status.
/// `None`: not a runtime call, so the program runs as the app.
pub fn dispatch() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    run(&args)
}

/// [`dispatch`] with explicit arguments (without the program name).
pub fn run(args: &[String]) -> Option<i32> {
    let first = args.first()?;
    if first == SUPERVISE {
        let dir = PathBuf::from(args.get(1).cloned().unwrap_or_default());
        return Some(supervise::supervise(&dir));
    }
    is_runtime_call(args).then(|| cli(args))
}

/// A runtime call is `--version` (or `-v`) on its own, or known global flags followed by a
/// runc verb. Anything else, an unknown flag included, leaves the arguments to the app.
fn is_runtime_call(args: &[String]) -> bool {
    if let [only] = args
        && (only == "--version" || only == "-v")
    {
        return true;
    }
    let mut rest = args;
    while let Some(first) = rest.first() {
        if !first.starts_with('-') {
            return VERBS.contains(&first.as_str());
        }
        let (name, inline) = split_flag(first);
        match name {
            "--root" | "--log" | "--log-format" if inline.is_none() => {
                rest = &rest[rest.len().min(2)..];
            }
            "--root" | "--log" | "--log-format" | "--debug" | "--systemd-cgroup" => {
                rest = &rest[1..];
            }
            _ => return false,
        }
    }
    false
}

struct Global {
    root: PathBuf,
    log: Option<PathBuf>,
}

fn cli(args: &[String]) -> i32 {
    let mut global = Global {
        root: PathBuf::from(DEFAULT_ROOT),
        log: None,
    };
    let mut rest = args;
    while let Some(flag) = rest.first().filter(|a| a.starts_with('-')) {
        let (name, inline) = split_flag(flag);
        let value = |rest: &mut &[String]| -> Option<String> {
            if let Some(v) = inline.clone() {
                *rest = &rest[1..];
                Some(v)
            } else {
                let v = rest.get(1).cloned();
                *rest = &rest[rest.len().min(2)..];
                v
            }
        };
        match name {
            "--root" => global.root = PathBuf::from(value(&mut rest).unwrap_or_default()),
            "--log" => global.log = value(&mut rest).map(PathBuf::from),
            "--log-format" => {
                value(&mut rest);
            }
            "--debug" | "--systemd-cgroup" => rest = &rest[1..],
            "--version" | "-v" => {
                println!(
                    "runc version 1.1.0-punk-microvm\ncommit: punk-runtime-roc-microvm {}\nspec: 1.0.2\npunk-microvm contract: {:?}",
                    env!("CARGO_PKG_VERSION"),
                    crate::contract::SUPPORTED
                );
                return 0;
            }
            _ => return fail(&global, args, &format!("unsupported global flag {flag}")),
        }
    }
    trace(&global, args);
    let Some((verb, verb_args)) = rest.split_first() else {
        return fail(&global, args, "no command");
    };
    let result = match verb.as_str() {
        "create" => create(&global, verb_args),
        "start" => start(&global, verb_args),
        "state" => state(&global, verb_args),
        "kill" => kill(&global, verb_args),
        "delete" => delete(&global, verb_args),
        _ => Err(format!("unsupported command {verb}")),
    };
    match result {
        Ok(()) => 0,
        Err(message) => fail(&global, args, &message),
    }
}

fn split_flag(flag: &str) -> (&str, Option<String>) {
    match flag.split_once('=') {
        Some((name, value)) => (name, Some(value.to_owned())),
        None => (flag, None),
    }
}

/// Appends the call to `<root>/punk-microvm-calls.log`.
fn trace(global: &Global, args: &[String]) {
    let _ = fs::create_dir_all(&global.root);
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(global.root.join("punk-microvm-calls.log"))
    {
        let _ = writeln!(file, "{}", args.join(" "));
    }
}

/// Refuses: a runc-style JSON error line in `--log` (the shim reads it) and on stderr.
fn fail(global: &Global, args: &[String], message: &str) -> i32 {
    trace(global, &[format!("REFUSED ({message}):"), args.join(" ")]);
    if let Some(log) = &global.log
        && let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log)
    {
        let line = json!({"level": "error", "msg": message, "time": rfc3339(SystemTime::now())});
        let _ = writeln!(file, "{line}");
    }
    eprintln!("punk-microvm: {message}");
    1
}

fn state_dir(global: &Global, id: &str) -> Result<PathBuf, String> {
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        || id.starts_with('.')
    {
        return Err(format!("invalid container id {id:?}"));
    }
    Ok(global.root.join(id))
}

/// A verb's flags, with their values.
type Flags = Vec<(String, Option<String>)>;

/// Splits a verb's arguments into flags (with values where `with_value` says) and positional
/// arguments; refuses any flag not listed.
fn parse<'a>(
    args: &'a [String],
    with_value: &[&str],
    without: &[&str],
) -> Result<(Flags, Vec<&'a str>), String> {
    let (mut flags, mut positional) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg.starts_with('-') && positional.is_empty() {
            let (name, inline) = split_flag(arg);
            if with_value.contains(&name) {
                let value = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or(format!("{name} needs a value"))?
                    }
                };
                flags.push((name.to_owned(), Some(value)));
            } else if without.contains(&name) {
                flags.push((name.to_owned(), None));
            } else {
                return Err(format!("unsupported flag {arg}"));
            }
        } else {
            positional.push(arg.as_str());
        }
        i += 1;
    }
    Ok((flags, positional))
}

fn flag<'a>(flags: &'a [(String, Option<String>)], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .find(|(n, _)| n == name)
        .and_then(|(_, v)| v.as_deref())
}

fn create(global: &Global, args: &[String]) -> Result<(), String> {
    let (flags, positional) = parse(
        args,
        &[
            "--bundle",
            "-b",
            "--pid-file",
            "--console-socket",
            "--preserve-fds",
        ],
        &["--no-pivot", "--no-new-keyring"],
    )?;
    if flag(&flags, "--console-socket").is_some() {
        return Err("a terminal (--console-socket) is not supported".into());
    }
    if flag(&flags, "--preserve-fds").is_some_and(|n| n != "0") {
        return Err("--preserve-fds is not supported".into());
    }
    let [id] = positional[..] else {
        return Err("create takes one container id".into());
    };
    let bundle_dir = PathBuf::from(
        flag(&flags, "--bundle")
            .or(flag(&flags, "-b"))
            .unwrap_or("."),
    );
    let bundle_dir = bundle_dir
        .canonicalize()
        .map_err(|e| format!("bundle {}: {e}", bundle_dir.display()))?;
    let dir = state_dir(global, id)?;
    if dir.exists() {
        return Err(format!("container with id {id} already exists"));
    }
    // Check the bundle now, so a bad image fails `create`, not the task.
    let bundle = Bundle::open(&bundle_dir)?;
    bundle.check_process()?;
    let image = bundle.image()?;
    let env = bundle.env(&image)?;
    let netns = bundle.network_namespace()?;
    if let Some(path) = &netns
        && !path.exists()
    {
        return Err(format!(
            "network namespace {}: does not exist",
            path.display()
        ));
    }
    host_settings()?;
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let fifo = dir.join("exec.fifo");
    let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes())
        .map_err(|_| "state directory path has a NUL byte".to_owned())?;
    // SAFETY: a valid NUL-terminated path.
    if unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) } != 0 {
        return Err(format!("mkfifo: {}", std::io::Error::last_os_error()));
    }
    let record = json!({
        "id": id,
        "bundle": bundle_dir,
        "rootfs": bundle.rootfs,
        "created": rfc3339(SystemTime::now()),
        "contract": image.contract,
        "settings": env.settings.keys().collect::<Vec<_>>(),
        "dropped": env.dropped,
    });
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command.arg(SUPERVISE).arg(&dir).stdin(Stdio::null());
    if netns.is_none() {
        // A new network namespace for the task, made before `create` returns, so whoever
        // configures it through the task's pid (`ctr run --cni`) finds it.
        // SAFETY: unshare(2) in the child before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::unshare(libc::CLONE_NEWNET) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = command.spawn().map_err(|e| format!("supervisor: {e}"))?;
    let pid = child.id();
    // The supervisor outlives `create`: the shim (a subreaper) adopts and reaps it.
    std::mem::forget(child);
    let mut record = record;
    record["pid"] = json!(pid);
    fs::write(dir.join("state.json"), record.to_string()).map_err(|e| e.to_string())?;
    if let Some(pid_file) = flag(&flags, "--pid-file") {
        let tmp = format!("{pid_file}.tmp");
        fs::write(&tmp, pid.to_string()).map_err(|e| e.to_string())?;
        fs::rename(&tmp, pid_file).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The node's settings (see the module docs).
pub(crate) struct Host {
    pub firecracker: PathBuf,
    pub vcpus: u64,
    pub memory_mib: u64,
    pub secrets_timeout_secs: u64,
}

fn host_settings() -> Result<Host, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let path = exe.with_file_name("punk-microvm-host.json");
    let value = if path.exists() {
        bundle::read_json(&path, 64 * 1024)?
    } else {
        json!({})
    };
    let number = |key: &str, default: u64, max: u64| -> Result<u64, String> {
        match &value[key] {
            Value::Null => Ok(default),
            v => v
                .as_u64()
                .filter(|n| (1..=max).contains(n))
                .ok_or(format!("{}: {key} must be 1..={max}", path.display())),
        }
    };
    Ok(Host {
        firecracker: value["firecracker"]
            .as_str()
            .map(PathBuf::from)
            .unwrap_or_else(|| exe.with_file_name("firecracker")),
        vcpus: number("vcpus", 1, 32)?,
        memory_mib: number("memory_mib", 256, 64 * 1024)?,
        secrets_timeout_secs: number("secrets_timeout_secs", 30, 600)?,
    })
}

fn one_id<'a>(positional: &[&'a str], verb: &str) -> Result<&'a str, String> {
    match positional {
        [id, ..] => Ok(id),
        [] => Err(format!("{verb} needs a container id")),
    }
}

fn start(global: &Global, args: &[String]) -> Result<(), String> {
    let (_, positional) = parse(args, &[], &[])?;
    let dir = state_dir(global, one_id(&positional, "start")?)?;
    let fifo = dir.join("exec.fifo");
    if !fifo.exists() {
        return Err("cannot start a container that has stopped or already started".into());
    }
    // Opening the read end releases the supervisor, which is blocked opening the write end.
    let mut file = fs::File::open(&fifo).map_err(|e| format!("exec.fifo: {e}"))?;
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte)
        .map_err(|e| format!("exec.fifo: {e}"))?;
    Ok(())
}

/// created (waiting for `start`), running, or stopped (also when only a zombie is left).
fn status(dir: &Path, pid: i32) -> &'static str {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let alive = stat
        .rsplit_once(") ")
        .and_then(|(_, rest)| rest.chars().next())
        .is_some_and(|state| state != 'Z' && state != 'X');
    match (alive, dir.join("exec.fifo").exists()) {
        (false, _) => "stopped",
        (true, true) => "created",
        (true, false) => "running",
    }
}

fn load(global: &Global, id: &str) -> Result<(PathBuf, Value, i32), String> {
    let dir = state_dir(global, id)?;
    let record = bundle::read_json(&dir.join("state.json"), 1024 * 1024)
        .map_err(|_| format!("container {id} does not exist"))?;
    let pid = record["pid"]
        .as_i64()
        .and_then(|p| i32::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or(format!("container {id}: no pid"))?;
    Ok((dir, record, pid))
}

fn state(global: &Global, args: &[String]) -> Result<(), String> {
    let (_, positional) = parse(args, &[], &[])?;
    let id = one_id(&positional, "state")?;
    let (dir, record, pid) = load(global, id)?;
    let status = status(&dir, pid);
    let out = json!({
        "ociVersion": "1.0.2",
        "id": id,
        "pid": if status == "stopped" { 0 } else { pid },
        "status": status,
        "bundle": record["bundle"],
        "rootfs": record["rootfs"],
        "created": record["created"],
        "owner": "",
        "annotations": {},
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    Ok(())
}

fn signal_number(name: &str) -> Result<i32, String> {
    if let Ok(n) = name.parse::<i32>() {
        return Ok(n);
    }
    let name = name.strip_prefix("SIG").unwrap_or(name);
    Ok(match name {
        "TERM" => libc::SIGTERM,
        "KILL" => libc::SIGKILL,
        "INT" => libc::SIGINT,
        "HUP" => libc::SIGHUP,
        "QUIT" => libc::SIGQUIT,
        "USR1" => libc::SIGUSR1,
        "USR2" => libc::SIGUSR2,
        _ => return Err(format!("unsupported signal {name}")),
    })
}

fn kill(global: &Global, args: &[String]) -> Result<(), String> {
    // `--all` is the same as a plain kill: the task has one process, the supervisor.
    let (_, positional) = parse(args, &[], &["--all", "-a"])?;
    let id = one_id(&positional, "kill")?;
    let signal = signal_number(positional.get(1).copied().unwrap_or("SIGTERM"))?;
    let (dir, _, pid) = load(global, id)?;
    if status(&dir, pid) == "stopped" {
        return Err("container not running".into());
    }
    // SAFETY: plain kill(2).
    if unsafe { libc::kill(pid, signal) } != 0 {
        return Err(format!("kill: {}", std::io::Error::last_os_error()));
    }
    Ok(())
}

fn delete(global: &Global, args: &[String]) -> Result<(), String> {
    let (flags, positional) = parse(args, &[], &["--force", "-f"])?;
    let id = one_id(&positional, "delete")?;
    let (dir, _, pid) = load(global, id)?;
    let force = !flags.is_empty();
    match status(&dir, pid) {
        "stopped" => {}
        "created" | "running" if force => {
            // SAFETY: plain kill(2); the supervisor's Firecracker dies with it (PDEATHSIG).
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        other => {
            return Err(format!(
                "cannot delete container {id} that is {other}: use --force"
            ));
        }
    }
    fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))
}

/// `time` as RFC 3339 in UTC, to the second.
fn rfc3339(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn only_runtime_calls_are_dispatched() {
        assert_eq!(run(&[]), None);
        assert_eq!(run(&strings(&["serve"])), None);
        assert_eq!(run(&strings(&["--port", "8080"])), None);
        assert_eq!(run(&strings(&["--version"])), Some(0));
        let root = std::env::temp_dir().join(format!("punk-runtime-rt-{}", std::process::id()));
        let root = root.to_string_lossy().into_owned();
        assert_eq!(run(&strings(&["--root", &root, "frobnicate", "x"])), None);
        assert_eq!(run(&strings(&["--debug"])), None);
        assert_eq!(run(&strings(&["-v", "x"])), None);
        assert_eq!(run(&strings(&["--root", &root, "state", "nope"])), Some(1));
        assert_eq!(
            run(&strings(&["--root", &root, "state", "../etc"])),
            Some(1)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_runtime_call_needs_a_verb() {
        assert!(is_runtime_call(&strings(&["start", "id"])));
        assert!(is_runtime_call(&strings(&[
            "--root",
            "/run/containerd/runc/default",
            "--log",
            "/run/x/log.json",
            "--log-format",
            "json",
            "--systemd-cgroup",
            "create",
            "--bundle",
            "/b",
            "--pid-file",
            "/b/init.pid",
            "id",
        ])));
        assert!(is_runtime_call(&strings(&[
            "--root=/r",
            "kill",
            "id",
            "15"
        ])));
        assert!(!is_runtime_call(&strings(&["--port", "8080", "start"])));
        assert!(!is_runtime_call(&strings(&["--root", "/r"])));
        assert!(!is_runtime_call(&strings(&["--root", "start"])));
    }

    #[test]
    fn rfc3339_formats_utc() {
        assert_eq!(rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_765_929_600 + 3_723)),
            "2025-12-17T01:02:03Z"
        );
    }

    #[test]
    fn flags_outside_the_list_are_refused() {
        let args = strings(&["--bundle", "/b", "--pid-file=/p", "id"]);
        let (flags, positional) = parse(&args, &["--bundle", "--pid-file"], &[]).unwrap();
        assert_eq!(flag(&flags, "--bundle"), Some("/b"));
        assert_eq!(flag(&flags, "--pid-file"), Some("/p"));
        assert_eq!(positional, ["id"]);
        assert!(parse(&strings(&["--detach", "id"]), &[], &[]).is_err());
    }
}
