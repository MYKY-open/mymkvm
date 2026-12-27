//! Minimal QMP client over unix socket (system_powerdown for ACPI shutdown).

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

/// Connect to the QMP socket (retrying until timeout), negotiate capabilities,
/// run one command, return the raw reply line.
pub fn qmp_command(socket: &Path, execute: &str, timeout: Duration) -> Result<String, String> {
    qmp_command_with_args(socket, execute, None, timeout)
}

/// Like `qmp_command` but with a JSON arguments object.
pub fn qmp_command_with_args(
    socket: &Path,
    execute: &str,
    args: Option<serde_json::Value>,
    timeout: Duration,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let stream = loop {
        match UnixStream::connect(socket) {
            Ok(s) => break s,
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(format!("connect qmp {}: {e}", socket.display()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut w = stream.try_clone().map_err(|e| e.to_string())?;
    let mut r = BufReader::new(stream);
    let mut line = String::new();
    // greeting
    r.read_line(&mut line).map_err(|e| format!("qmp greeting: {e}"))?;
    if !line.contains("QMP") {
        return Err("unexpected qmp greeting".into());
    }
    w.write_all(b"{\"execute\":\"qmp_capabilities\"}\n").map_err(|e| e.to_string())?;
    w.flush().ok();
    line.clear();
    r.read_line(&mut line).map_err(|e| format!("qmp caps: {e}"))?;
    let mut req = serde_json::json!({"execute": execute});
    if let Some(a) = args {
        req["arguments"] = a;
    }
    let cmd = format!("{req}\n");
    w.write_all(cmd.as_bytes()).map_err(|e| e.to_string())?;
    w.flush().ok();
    line.clear();
    r.read_line(&mut line).map_err(|e| format!("qmp {execute}: {e}"))?;
    Ok(line.trim().to_string())
}

/// Dump the guest VGA screen to a PPM file.
pub fn screendump(socket: &Path, path: &Path, timeout: Duration) -> Result<(), String> {
    let reply = qmp_command_with_args(
        socket,
        "screendump",
        Some(serde_json::json!({"filename": path.display().to_string()})),
        timeout,
    )?;
    if reply.contains("\"error\"") {
        return Err(format!("screendump rejected: {reply}"));
    }
    Ok(())
}

/// Ask QEMU for ACPI powerdown (guest sees a power button press).
pub fn system_powerdown(socket: &Path, timeout: Duration) -> Result<(), String> {
    let reply = qmp_command(socket, "system_powerdown", timeout)?;
    if reply.contains("\"error\"") {
        return Err(format!("system_powerdown rejected: {reply}"));
    }
    Ok(())
}
