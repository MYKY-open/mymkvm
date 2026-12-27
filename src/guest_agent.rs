//! Optional qemu-guest-agent client (virtio-serial socket): ping, graceful shutdown,
//! network info, fs freeze/thaw. Everything degrades gracefully when no agent is present.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

fn send(socket: &Path, cmd: &str, args: Option<Value>) -> Result<Value, String> {
    let stream = UnixStream::connect(socket).map_err(|e| format!("connect qga: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut w = stream.try_clone().map_err(|e| e.to_string())?;
    let mut r = BufReader::new(stream);
    let mut req = json!({"execute": cmd});
    if let Some(a) = args {
        req["arguments"] = a;
    }
    let mut line = req.to_string();
    line.push('\n');
    w.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    w.flush().ok();
    let mut resp = String::new();
    r.read_line(&mut resp).map_err(|e| format!("qga read: {e}"))?;
    let v: Value = serde_json::from_str(resp.trim()).map_err(|e| format!("qga json: {e} ({resp})"))?;
    if let Some(err) = v.get("error") {
        return Err(format!("qga error: {err}"));
    }
    Ok(v.get("return").cloned().unwrap_or(Value::Null))
}

/// True if a guest agent answers a ping.
pub fn ping(socket: &Path) -> bool {
    send(socket, "guest-ping", None).is_ok()
}

/// Graceful guest shutdown via the agent.
pub fn shutdown(socket: &Path) -> Result<(), String> {
    send(socket, "guest-shutdown", None).map(|_| ())
}

/// Freeze/thaw guest filesystems (used around manual snapshots if an agent is present).
pub fn fsfreeze(socket: &Path, freeze: bool) -> Result<(), String> {
    let cmd = if freeze { "guest-fsfreeze-freeze" } else { "guest-fsfreeze-thaw" };
    send(socket, cmd, None).map(|_| ())
}

/// IPv4 addresses reported by the guest agent.
pub fn ipv4_addrs(socket: &Path) -> Vec<String> {
    let Ok(v) = send(socket, "guest-network-get-interfaces", None) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(ifaces) = v.as_array() {
        for i in ifaces {
            if let Some(addrs) = i.get("ip-addresses").and_then(|a| a.as_array()) {
                for a in addrs {
                    let ty = a.get("ip-address-type").and_then(|t| t.as_str()).unwrap_or("");
                    if ty == "ipv4" {
                        if let Some(ip) = a.get("ip-address").and_then(|x| x.as_str()) {
                            if ip != "127.0.0.1" {
                                out.push(ip.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// QGA socket path for a VM.
pub fn socket_path(data_dir: &Path, vmid: &str) -> std::path::PathBuf {
    data_dir.join("run").join(format!("{vmid}.qga.sock"))
}
