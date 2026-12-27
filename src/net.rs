//! slirp user-mode networking: slirp NIC arg builder, editable hostfwd rules.

use crate::vm::VmMeta;

/// Validate one hostfwd rule: `<proto>:[hostaddr]:hostport-:guestport` (slirp syntax).
pub fn validate_hostfwd(rule: &str) -> Result<(), String> {
    let r = rule.trim();
    if r.is_empty() {
        return Err("empty rule".into());
    }
    let (proto, rest) = r.split_once(':').ok_or("missing proto: (e.g. tcp::2222-:22)")?;
    if !matches!(proto, "tcp" | "udp") {
        return Err(format!("proto must be tcp or udp, got '{proto}'"));
    }
    let Some((host, guest)) = rest.split_once('-') else {
        return Err("missing '-' between host and guest ports (e.g. tcp::2222-:22)".into());
    };
    let guest = guest.trim_start_matches(':');
    if guest.is_empty() || guest.parse::<u16>().is_err() {
        return Err(format!("bad guest port '{guest}'"));
    }
    // host side: [addr]:port (port may be empty = auto)
    let (addr, port) = match host.rsplit_once(':') {
        Some((a, p)) => (a.trim_start_matches(':'), p),
        None => ("", host),
    };
    if !port.is_empty() && port.parse::<u16>().is_err() {
        return Err(format!("bad host port '{port}'"));
    }
    if !addr.is_empty() && addr.parse::<std::net::Ipv4Addr>().is_err() {
        return Err(format!("bad host addr '{addr}'"));
    }
    Ok(())
}

/// Build the `-netdev` argument for slirp with optional hostfwd rules.
pub fn netdev_arg(hostfwd: &[String]) -> String {
    let mut s = String::from("user,id=n0");
    for r in hostfwd {
        let r = r.trim();
        if !r.is_empty() {
            s.push_str(",hostfwd=");
            s.push_str(r);
        }
    }
    s
}

/// Deterministic MAC per VM (52:54:00:xx:xx:xx) so DHCP leases stay stable.
pub fn mac_for(vmid: &str) -> String {
    let h = blake3::hash(vmid.as_bytes());
    let b = h.as_bytes();
    format!("52:54:00:{:02x}:{:02x}:{:02x}", b[0], b[1], b[2])
}

/// Validate + normalize hostfwd list from the UI.
pub fn validate_all(rules: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for r in rules {
        let t = r.trim();
        if t.is_empty() {
            continue;
        }
        validate_hostfwd(t)?;
        out.push(t.to_string());
    }
    Ok(out)
}

pub fn summary(meta: &VmMeta) -> String {
    if meta.hostfwd.is_empty() {
        "slirp (10.0.2.15 DHCP), no hostfwd".into()
    } else {
        format!("slirp, hostfwd: {}", meta.hostfwd.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hostfwd_validation() {
        assert!(validate_hostfwd("tcp::2222-:22").is_ok());
        assert!(validate_hostfwd("tcp:127.0.0.1:8080-:80").is_ok());
        assert!(validate_hostfwd("udp::5353-:53").is_ok());
        assert!(validate_hostfwd("tcp::2222").is_err());
        assert!(validate_hostfwd("http::80-:80").is_err());
        assert!(validate_hostfwd("tcp::notaport-:22").is_err());
        assert!(validate_hostfwd("tcp::2222-:99999").is_err());
    }

    #[test]
    fn netdev_arg_builds() {
        assert_eq!(netdev_arg(&[]), "user,id=n0");
        assert_eq!(netdev_arg(&["tcp::2222-:22".into()]), "user,id=n0,hostfwd=tcp::2222-:22");
    }

    #[test]
    fn mac_is_stable_per_vm() {
        let m1 = mac_for("abcdef01");
        let m2 = mac_for("abcdef01");
        assert_eq!(m1, m2);
        assert!(m1.starts_with("52:54:00:"));
        assert_ne!(mac_for("00000000"), m1);
    }
}
