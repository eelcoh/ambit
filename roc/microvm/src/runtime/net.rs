//! The guest's network, set up inside the task's network namespace (which the supervisor has
//! joined): a tap for Firecracker, joined to the pod's interface with `tc` mirred redirects in
//! both directions, as firecracker-containerd and Kata do. The guest takes the pod interface's
//! address, gateway and MAC (static configuration through boot arguments, no DHCP); the pod's
//! interface keeps its address, but its traffic never reaches the namespace's own stack.
//!
//! Uses `ip` and `tc` from iproute2 on the node.

use std::net::Ipv4Addr;
use std::process::Command;

use serde_json::Value;

/// The tap device inside the task's namespace (one per namespace, so tasks can't share one).
pub const TAP: &str = "punktap0";

#[derive(Debug, PartialEq)]
pub struct PodNet {
    pub iface: String,
    pub ip: Ipv4Addr,
    pub prefix: u8,
    pub gateway: Ipv4Addr,
    pub mac: String,
    pub mtu: u64,
}

impl PodNet {
    pub fn mask(&self) -> Ipv4Addr {
        let bits = u32::MAX
            .checked_shl(32 - u32::from(self.prefix))
            .unwrap_or(0);
        Ipv4Addr::from(bits)
    }
}

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e} (the node needs iproute2)"))?;
    if !out.status.success() {
        return Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn json(program: &str, args: &[&str]) -> Result<Value, String> {
    let text = run(program, args)?;
    serde_json::from_str(&text).map_err(|e| format!("{program} {}: {e}", args.join(" ")))
}

/// Reads the pod's interface: `eth0` if it has an IPv4 address, else the only other one that
/// does (never the tap of an earlier task in the same namespace).
pub fn pod_interface() -> Result<PodNet, String> {
    let links = json("ip", &["-j", "-4", "addr", "show"])?;
    let routes = json("ip", &["-j", "-4", "route", "show", "default"])?;
    pick(&links, &routes)
}

fn pick(links: &Value, routes: &Value) -> Result<PodNet, String> {
    let candidates: Vec<&Value> = links
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["ifname"] != "lo" && l["ifname"] != TAP)
        .filter(|l| inet(l).is_some())
        .collect();
    let link = match candidates.iter().find(|l| l["ifname"] == "eth0") {
        Some(link) => *link,
        None => match candidates.as_slice() {
            [one] => *one,
            [] => {
                return Err(
                    "the task's network namespace has no interface with an IPv4 address".into(),
                );
            }
            _ => {
                return Err(
                    "the task's network namespace has several interfaces and none is eth0".into(),
                );
            }
        },
    };
    let iface = link["ifname"].as_str().unwrap_or_default().to_owned();
    let (ip, prefix) = inet(link).unwrap_or((Ipv4Addr::UNSPECIFIED, 0));
    let gateway = routes
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["dev"] == iface.as_str())
        .find_map(|r| r["gateway"].as_str()?.parse::<Ipv4Addr>().ok())
        .ok_or(format!("{iface}: no default route with a gateway"))?;
    let mac = link["address"]
        .as_str()
        .filter(|m| m.len() == 17)
        .ok_or(format!("{iface}: no MAC address"))?
        .to_owned();
    let mtu = link["mtu"].as_u64().unwrap_or(1500);
    Ok(PodNet {
        iface,
        ip,
        prefix,
        gateway,
        mac,
        mtu,
    })
}

fn inet(link: &Value) -> Option<(Ipv4Addr, u8)> {
    link["addr_info"]
        .as_array()?
        .iter()
        .filter(|a| a["family"] == "inet")
        .find_map(|a| {
            let ip = a["local"].as_str()?.parse().ok()?;
            let prefix = u8::try_from(a["prefixlen"].as_u64()?).ok()?;
            (prefix <= 32).then_some((ip, prefix))
        })
}

/// Creates the tap and redirects all traffic between it and the pod's interface. An earlier
/// task's tap in the same namespace (a restarted container) is replaced.
pub fn connect_tap(pod: &PodNet) -> Result<(), String> {
    let _ = run("ip", &["link", "del", TAP]);
    run("ip", &["tuntap", "add", "dev", TAP, "mode", "tap"])?;
    let mtu = pod.mtu.to_string();
    run("ip", &["link", "set", "dev", TAP, "mtu", &mtu, "up"])?;
    for (from, to) in [(pod.iface.as_str(), TAP), (TAP, pod.iface.as_str())] {
        let _ = run("tc", &["qdisc", "del", "dev", from, "ingress"]);
        run("tc", &["qdisc", "add", "dev", from, "ingress"])?;
        run(
            "tc",
            &[
                "filter", "add", "dev", from, "parent", "ffff:", "protocol", "all", "u32", "match",
                "u8", "0", "0", "action", "mirred", "egress", "redirect", "dev", to,
            ],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link(name: &str, ip: &str, prefix: u64) -> Value {
        json!({"ifname": name, "address": "0a:58:0a:f4:00:05", "mtu": 1450,
               "addr_info": [{"family": "inet", "local": ip, "prefixlen": prefix}]})
    }

    #[test]
    fn the_pod_interface_is_eth0_with_its_gateway() {
        let links = json!([{"ifname": "lo", "addr_info": [{"family": "inet", "local": "127.0.0.1", "prefixlen": 8}]},
                           link("punktap0", "10.9.9.9", 24),
                           link("eth0", "10.244.0.5", 24)]);
        let routes = json!([{"dst": "default", "gateway": "10.244.0.1", "dev": "eth0"}]);
        let pod = pick(&links, &routes).unwrap();
        assert_eq!(
            pod,
            PodNet {
                iface: "eth0".into(),
                ip: Ipv4Addr::new(10, 244, 0, 5),
                prefix: 24,
                gateway: Ipv4Addr::new(10, 244, 0, 1),
                mac: "0a:58:0a:f4:00:05".into(),
                mtu: 1450,
            }
        );
        assert_eq!(pod.mask(), Ipv4Addr::new(255, 255, 255, 0));
    }

    #[test]
    fn missing_or_ambiguous_networks_are_refused() {
        let routes = json!([{"dst": "default", "gateway": "10.0.0.1", "dev": "veth1"}]);
        assert!(pick(&json!([]), &routes).is_err());
        let one = json!([link("veth1", "10.0.0.5", 24)]);
        assert_eq!(pick(&one, &routes).unwrap().iface, "veth1");
        let two = json!([link("veth1", "10.0.0.5", 24), link("veth2", "10.0.1.5", 24)]);
        assert!(pick(&two, &routes).is_err());
        assert!(pick(&one, &json!([])).is_err());
    }

    #[test]
    fn masks_follow_the_prefix() {
        let mut pod = pick(
            &json!([link("eth0", "10.0.0.5", 32)]),
            &json!([{"gateway": "169.254.1.1", "dev": "eth0"}]),
        )
        .unwrap();
        assert_eq!(pod.mask(), Ipv4Addr::new(255, 255, 255, 255));
        pod.prefix = 0;
        assert_eq!(pod.mask(), Ipv4Addr::new(0, 0, 0, 0));
        pod.prefix = 20;
        assert_eq!(pod.mask(), Ipv4Addr::new(255, 255, 240, 0));
    }
}
