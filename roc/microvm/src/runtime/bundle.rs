//! What the runtime reads from an OCI bundle: the spec (`config.json`, written by containerd),
//! the image's contract file, and from them the guest's boot environment and settings.

use std::collections::BTreeMap;
use std::fs;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::contract::{BOOT_ENV, IMAGE_FILE, SECRETS_URL_ENV, SUPPORTED};

const MAX_IMAGE_FILE: u64 = 64 * 1024;
const MAX_SPEC: u64 = 4 * 1024 * 1024;

pub struct Bundle {
    pub spec: Value,
    pub rootfs: PathBuf,
}

/// The image's side of the contract (see [`crate::contract::IMAGE_FILE`]).
#[derive(Debug)]
pub struct Image {
    pub contract: u32,
    pub guest: PathBuf,
    pub loader: PathBuf,
    pub settings: Vec<String>,
}

/// The task's environment, sorted by where each variable goes.
#[derive(Debug, Default, PartialEq)]
pub struct Env {
    /// Hermit `env=` boot arguments: only [`BOOT_ENV`] names.
    pub boot: Vec<(String, String)>,
    /// The guest's settings, for MMDS. Never logged or written.
    pub settings: BTreeMap<String, String>,
    /// Names of variables dropped (only names are ever logged).
    pub dropped: Vec<String>,
}

impl std::fmt::Debug for Bundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bundle")
            .field("rootfs", &self.rootfs)
            .finish()
    }
}

pub fn read_json(path: &Path, limit: u64) -> Result<Value, String> {
    let file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::Read::take(file, limit + 1), &mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > limit {
        return Err(format!("{}: larger than {limit} bytes", path.display()));
    }
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
}

impl Bundle {
    pub fn open(dir: &Path) -> Result<Self, String> {
        let spec = read_json(&dir.join("config.json"), MAX_SPEC)?;
        let root = spec["root"]["path"].as_str().unwrap_or("rootfs");
        let rootfs = rootfs_in(dir, root)?;
        Ok(Self { spec, rootfs })
    }

    /// A file of the image: an absolute path inside the rootfs that stays inside it, symlinks
    /// resolved.
    pub fn in_rootfs(&self, path: &str) -> Result<PathBuf, String> {
        let rel = path
            .strip_prefix('/')
            .ok_or(format!("{path}: not an absolute path"))?;
        let full = self
            .rootfs
            .join(rel)
            .canonicalize()
            .map_err(|e| format!("{path}: {e}"))?;
        if !full.starts_with(&self.rootfs) {
            return Err(format!("{path}: leaves the image"));
        }
        Ok(full)
    }

    /// Checks the process part of the spec that the runtime can't honour.
    pub fn check_process(&self) -> Result<(), String> {
        let process = &self.spec["process"];
        if process["terminal"].as_bool() == Some(true) {
            return Err("a terminal (process.terminal) is not supported".into());
        }
        Ok(())
    }

    pub fn image(&self) -> Result<Image, String> {
        let path = self.in_rootfs(IMAGE_FILE).map_err(|e| {
            format!("not a punk microVM image ({IMAGE_FILE} is missing or invalid): {e}")
        })?;
        parse_image(&read_json(&path, MAX_IMAGE_FILE)?, |p| self.in_rootfs(p))
    }

    /// The task's network namespace: `Some(path)` to join one that exists (a Kubernetes pod's,
    /// from CNI), `None` for a new one the runtime creates, as runc does (`ctr run --cni`
    /// then configures it through the task's pid before `start`). Host networking (no network
    /// namespace) is refused.
    pub fn network_namespace(&self) -> Result<Option<PathBuf>, String> {
        let namespaces = self.spec["linux"]["namespaces"].as_array();
        let network = namespaces
            .into_iter()
            .flatten()
            .find(|ns| ns["type"] == "network")
            .ok_or("host networking is not supported: the task needs its own network namespace")?;
        Ok(network["path"]
            .as_str()
            .filter(|p| !p.is_empty())
            .map(PathBuf::from))
    }

    /// Up to two DNS servers from the file mounted at `/etc/resolv.conf` (the pod's), if any.
    /// The mount source is a node path from `config.json` (written by containerd); only IPv4
    /// `nameserver` addresses are taken from it, so even a wrong path can't leak more.
    pub fn dns_servers(&self) -> Vec<Ipv4Addr> {
        let source = self.spec["mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["destination"] == "/etc/resolv.conf")
            .filter_map(|m| m["source"].as_str())
            .next_back();
        source
            .and_then(|s| fs::read_to_string(s).ok())
            .map(|text| nameservers(&text))
            .unwrap_or_default()
    }

    /// Sorts the task's environment (see [`Env`]).
    pub fn env(&self, image: &Image) -> Result<Env, String> {
        let entries = self.spec["process"]["env"].as_array();
        let entries: Vec<&str> = entries
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        sort_env(&entries, &image.settings)
    }
}

/// The rootfs, which must resolve inside the bundle (ADR 0020, amendment point 2): an absolute
/// or `..` `root.path` would make any directory on the node the "image", and the runtime runs
/// as root.
fn rootfs_in(dir: &Path, root: &str) -> Result<PathBuf, String> {
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("bundle {}: {e}", dir.display()))?;
    let rootfs = dir.join(root);
    let rootfs = rootfs
        .canonicalize()
        .map_err(|e| format!("rootfs {}: {e}", rootfs.display()))?;
    if rootfs == dir || !rootfs.starts_with(&dir) {
        return Err(format!("rootfs {root}: not inside the bundle"));
    }
    Ok(rootfs)
}

fn parse_image(
    value: &Value,
    resolve: impl Fn(&str) -> Result<PathBuf, String>,
) -> Result<Image, String> {
    let contract = value["contract"]
        .as_u64()
        .ok_or(format!("{IMAGE_FILE}: no contract version"))?;
    let contract = u32::try_from(contract).unwrap_or(u32::MAX);
    if !SUPPORTED.contains(&contract) {
        return Err(format!(
            "the image needs runtime contract version {contract}, this runtime supports {SUPPORTED:?}: \
             install a punk-microvm release that supports it"
        ));
    }
    let path = |key: &str| -> Result<PathBuf, String> {
        let p = value[key]
            .as_str()
            .ok_or(format!("{IMAGE_FILE}: no {key}"))?;
        resolve(p).map_err(|e| format!("{IMAGE_FILE}: {key}: {e}"))
    };
    let mut settings = Vec::new();
    for name in value["settings"].as_array().into_iter().flatten() {
        let name = name
            .as_str()
            .filter(|n| setting_name_ok(n))
            .ok_or(format!("{IMAGE_FILE}: invalid setting name {name}"))?;
        settings.push(name.to_owned());
    }
    Ok(Image {
        contract,
        guest: path("guest")?,
        loader: path("loader")?,
        settings,
    })
}

/// A setting name: `[A-Z_][A-Z0-9_]*`, and not one the runtime owns.
fn setting_name_ok(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && name.len() <= 128
        && !BOOT_ENV.contains(&name)
        && name != SECRETS_URL_ENV
        && !name.starts_with("HERMIT_")
}

fn sort_env(entries: &[&str], settings: &[String]) -> Result<Env, String> {
    let mut env = Env::default();
    for entry in entries {
        let (name, value) = entry.split_once('=').unwrap_or((entry, ""));
        if BOOT_ENV.contains(&name) {
            if !boot_value_ok(name, value) {
                return Err(format!("{name}: not a valid value"));
            }
            env.boot.retain(|(n, _)| n != name);
            env.boot.push((name.to_owned(), value.to_owned()));
        } else if settings.iter().any(|s| s == name) {
            env.settings.insert(name.to_owned(), value.to_owned());
        } else {
            env.dropped.push(name.to_owned());
        }
    }
    Ok(env)
}

fn boot_value_ok(name: &str, value: &str) -> bool {
    match name {
        "PORT" => value.parse::<u16>().is_ok_and(|p| p > 0),
        _ => false,
    }
}

fn nameservers(resolv_conf: &str) -> Vec<Ipv4Addr> {
    resolv_conf
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.trim().parse::<Ipv4Addr>().ok())
        .take(2)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resolve(p: &str) -> Result<PathBuf, String> {
        Ok(PathBuf::from(p))
    }

    #[test]
    fn the_image_file_is_checked() {
        let ok = json!({"contract": 1, "guest": "/app", "loader": "/hermit-loader",
                        "settings": ["DATABASE_URL", "API_KEY"]});
        let image = parse_image(&ok, resolve).unwrap();
        assert_eq!(image.contract, 1);
        assert_eq!(image.settings, ["DATABASE_URL", "API_KEY"]);
        let future = json!({"contract": 2, "guest": "/app", "loader": "/l"});
        let err = parse_image(&future, resolve).unwrap_err();
        assert!(err.contains("contract version 2"), "{err}");
        assert!(parse_image(&json!({"guest": "/app", "loader": "/l"}), resolve).is_err());
        assert!(parse_image(&json!({"contract": 1, "loader": "/l"}), resolve).is_err());
        for bad in ["PORT", "PUNK_SECRETS_URL", "HERMIT_IP", "lower", "A-B", ""] {
            let image = json!({"contract": 1, "guest": "/a", "loader": "/l", "settings": [bad]});
            assert!(parse_image(&image, resolve).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_environment_is_sorted_and_secrets_never_reach_boot_arguments() {
        let settings = ["DATABASE_URL".to_owned()];
        let env = sort_env(
            &[
                "PATH=/bin",
                "PORT=8080",
                "DATABASE_URL=postgres://u:secret@db/x",
                "KUBERNETES_SERVICE_HOST=10.0.0.1",
                "NOVALUE",
            ],
            &settings,
        )
        .unwrap();
        assert_eq!(env.boot, [("PORT".to_owned(), "8080".to_owned())]);
        assert_eq!(env.settings["DATABASE_URL"], "postgres://u:secret@db/x");
        assert_eq!(env.dropped, ["PATH", "KUBERNETES_SERVICE_HOST", "NOVALUE"]);
        assert!(sort_env(&["PORT=80 -ip 1.2.3.4"], &settings).is_err());
        assert!(sort_env(&["PORT=0"], &settings).is_err());
    }

    #[test]
    fn the_rootfs_must_be_inside_the_bundle() {
        let base = std::env::temp_dir().join(format!("punk-runtime-rootfs-{}", std::process::id()));
        let bundle = base.join("bundle");
        fs::create_dir_all(bundle.join("rootfs")).unwrap();
        fs::create_dir_all(base.join("outside")).unwrap();
        let canonical = bundle.canonicalize().unwrap();
        assert_eq!(
            rootfs_in(&bundle, "rootfs").unwrap(),
            canonical.join("rootfs")
        );
        let outside = base.join("outside").canonicalize().unwrap();
        for bad in [outside.to_str().unwrap(), "../outside", ".", "rootfs/../.."] {
            let err = rootfs_in(&bundle, bad).unwrap_err();
            assert!(err.contains("not inside the bundle"), "{bad}: {err}");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn nameservers_come_from_resolv_conf() {
        let conf = "search x\nnameserver 10.96.0.10\nnameserver ::1\n nameserver 8.8.8.8\nnameserver 1.1.1.1\n";
        assert_eq!(
            nameservers(conf),
            [Ipv4Addr::new(10, 96, 0, 10), Ipv4Addr::new(8, 8, 8, 8)]
        );
    }
}
