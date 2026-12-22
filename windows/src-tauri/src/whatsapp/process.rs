// GOWA started by Coucou ("Start GOWA automatically", or after "Install WhatsApp"): a child of
// Coucou, on the address set in Settings, stopped when Coucou quits. Port of WhatsAppGOWAProcess.swift.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::Url;

use super::gateway::{self, gowa};

const MAX_AUTO_STARTS: u32 = 5;
const MAX_PROBE_BYTES: usize = 8 * 1024;
const READY_WAIT: Duration = Duration::from_secs(6);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    Free,
    Gowa,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Stopped,
    RunningOwned,
    ReusedExternal,
    PortConflict(u16),
    MissingBinary,
    BadUrl,
    SpawnFailed(String),
}

struct Running {
    child: Option<Child>,
    last_start: Option<Instant>,
    /// What the running GOWA was started with: changed, it is restarted; same, left alone.
    launched_with: Option<String>,
    start_count: u32,
}

static STATE: Mutex<Running> = Mutex::new(Running { child: None, last_start: None, launched_with: None, start_count: 0 });

/// Resets spawn backoff so an explicit Retry or update tries immediately.
pub fn reset_backoff() {
    let mut s = STATE.lock().unwrap();
    s.last_start = None;
    s.start_count = 0;
}

fn spawn_cooldown(attempts: u32) -> Duration {
    match attempts {
        0 => Duration::from_secs(0),
        1 => Duration::from_secs(5),
        2 => Duration::from_secs(15),
        3 => Duration::from_secs(45),
        _ => Duration::from_secs(60),
    }
}

/// Checks whether `127.0.0.1:<port>` is free, already running a GOWA HTTP server, or occupied by
/// an unrelated process. Strictly loopback-only with short timeouts and a small read cap.
pub fn probe_local_gateway(port: u16, credential: &str) -> Probe {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) else {
        return Probe::Free;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    let auth = if credential.contains(':') {
        format!("Authorization: Basic {}\r\n", gateway::base64(credential.as_bytes()))
    } else {
        String::new()
    };
    let req = format!("GET /devices HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n{auth}Connection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return Probe::Other;
    }
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while buf.len() < MAX_PROBE_BYTES {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Probe::Other;
    };
    let head = String::from_utf8_lossy(&buf[..split]);
    let status = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let body = &buf[split + 4..];
    if gowa::probe_ok(status, body) {
        Probe::Gowa
    } else {
        Probe::Other
    }
}

/// Where GOWA keeps its own WhatsApp session (its database, not Coucou's), and where Coucou
/// puts the binary it installs: the link survives restarts.
pub fn working_dir() -> PathBuf {
    crate::platform::local_dir().join("GOWA")
}

pub fn installed_binary() -> PathBuf {
    working_dir().join(if cfg!(windows) { "gowa.exe" } else { "gowa" })
}

/// A file Coucou may start: there, a file, and on Linux executable.
pub fn is_runnable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else { return false };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        path.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe"))
    }
}

/// Only ever on this computer: an address elsewhere is someone else's gateway.
pub fn local_port(url: &Url) -> Option<u16> {
    let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']');
    matches!(host, "127.0.0.1" | "localhost" | "::1").then(|| url.port_or_known_default()).flatten()
}

fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        Some(rest) => crate::platform::home_dir().join(rest),
        None => PathBuf::from(path),
    }
}

pub fn is_running() -> bool {
    let mut s = STATE.lock().unwrap();
    match s.child.as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => false,
    }
}

/// Brings GOWA in line with Settings without duplicating an already-running gateway or touching an
/// unrelated process on the port. Waits briefly for a newly spawned GOWA to answer `/devices`.
pub fn sync_checked(wanted: bool, binary: &str, url: &str, credential: &str) -> SyncOutcome {
    if !wanted {
        stop_now();
        return SyncOutcome::Stopped;
    }
    let path = expand(binary.trim());
    let Some(port) = Url::parse(url.trim()).ok().as_ref().and_then(local_port) else {
        stop_now();
        return SyncOutcome::BadUrl;
    };
    if binary.trim().is_empty() || !is_runnable(&path) {
        crate::log::line("whatsapp: GOWA binary missing or not runnable");
        stop_now();
        return SyncOutcome::MissingBinary;
    }
    let signature = [path.to_string_lossy().as_ref(), url.trim(), credential].join("\u{1F}");
    let mut s = STATE.lock().unwrap();
    let alive = s.child.as_mut().is_some_and(|c| matches!(c.try_wait(), Ok(None)));
    if alive {
        if s.launched_with.as_deref() == Some(&signature) {
            return SyncOutcome::RunningOwned;
        }
        stop_locked(&mut s); // waits for it to let go of the port and its database
    } else {
        // Before spawning a new GOWA, see if a healthy GOWA (e.g. surviving an abrupt restart) or
        // an unrelated process already owns the port.
        match probe_local_gateway(port, credential) {
            Probe::Gowa => {
                if s.launched_with.as_deref() != Some(&signature) || s.start_count == 0 {
                    crate::log::line(format!("whatsapp: reusing already-running GOWA on 127.0.0.1:{port}"));
                }
                s.launched_with = Some(signature);
                s.start_count = 0;
                return SyncOutcome::ReusedExternal;
            }
            Probe::Other => {
                crate::log::line(format!("whatsapp: port {port} is occupied by another process"));
                return SyncOutcome::PortConflict(port);
            }
            Probe::Free => {}
        }
        if s.launched_with.as_deref() == Some(&signature) {
            if s.start_count >= MAX_AUTO_STARTS {
                return SyncOutcome::SpawnFailed("max restarts reached".into());
            }
            if s.last_start.is_some_and(|t| t.elapsed() < spawn_cooldown(s.start_count)) {
                return SyncOutcome::SpawnFailed("cooling down".into());
            }
        }
    }
    let dir = working_dir();
    if let Err(err) = crate::platform::ensure_private_dir(&dir) {
        crate::log::line(format!("whatsapp: GOWA folder: {err}"));
        return SyncOutcome::SpawnFailed(err.to_string());
    }
    let mut cmd = Command::new(&path);
    cmd.args(gowa::launch_arguments(port))
        .current_dir(&dir)
        // GOWA's own output may name contacts or quote messages: it goes nowhere.
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Its own web dashboard is not needed (Coucou is the interface).
        .env("APP_UI_ENABLED", "false");
    // The credential goes through the environment, not the command line (any user sees that).
    if credential.contains(':') {
        cmd.env("APP_BASIC_AUTH", credential);
    } else {
        cmd.env_remove("APP_BASIC_AUTH");
    }
    crate::platform::no_console(&mut cmd);
    match cmd.spawn() {
        Ok(child) => {
            crate::log::line(format!("whatsapp: GOWA started (pid {})", child.id()));
            s.child = Some(child);
            s.last_start = Some(Instant::now());
            s.launched_with = Some(signature);
            s.start_count = s.start_count.saturating_add(1);
            drop(s);
            let deadline = Instant::now() + READY_WAIT;
            while Instant::now() < deadline {
                if !is_running() {
                    return SyncOutcome::SpawnFailed("exited during startup".into());
                }
                if probe_local_gateway(port, credential) == Probe::Gowa {
                    STATE.lock().unwrap().start_count = 0;
                    return SyncOutcome::RunningOwned;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            SyncOutcome::RunningOwned
        }
        Err(err) => {
            crate::log::line(format!("whatsapp: GOWA could not start: {err}"));
            s.last_start = Some(Instant::now());
            s.start_count = s.start_count.saturating_add(1);
            SyncOutcome::SpawnFailed(err.to_string())
        }
    }
}

/// Brings GOWA in line with Settings: started when asked to (and the gateway is GOWA on this
/// computer), restarted only when its binary, address or password changed, stopped otherwise.
pub fn sync(wanted: bool, binary: &str, url: &str, credential: &str) -> bool {
    matches!(sync_checked(wanted, binary, url, credential), SyncOutcome::RunningOwned | SyncOutcome::ReusedExternal)
}

fn stop_locked(s: &mut Running) {
    s.launched_with = None;
    s.start_count = 0;
    let Some(mut child) = s.child.take() else { return };
    if !matches!(child.try_wait(), Ok(None)) {
        return;
    }
    // Asked politely first on Linux, so it closes its database; Windows has no such signal for a
    // console-less child, and GOWA writes its session as it goes.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if !matches!(child.try_wait(), Ok(None)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Stops GOWA if Coucou started it, waiting a second at most (at quit, or before starting it
/// again so two never share its database).
pub fn stop_now() {
    stop_locked(&mut STATE.lock().unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_on_this_computer() {
        let port = |u: &str| local_port(&Url::parse(u).unwrap());
        assert_eq!(port("http://127.0.0.1:3000"), Some(3000));
        assert_eq!(port("http://localhost:3001/"), Some(3001));
        assert_eq!(port("http://[::1]:3002"), Some(3002));
        assert_eq!(port("http://127.0.0.1"), Some(80));
        assert_eq!(port("http://192.168.1.4:3000"), None);
        assert_eq!(port("http://gowa.example.com:3000"), None);
    }

    #[test]
    fn nothing_runs_without_a_binary() {
        assert!(!sync(true, "", "http://127.0.0.1:3000", ""));
        assert!(!sync(true, "/no/such/gowa", "http://127.0.0.1:3000", ""));
        assert!(!is_running());
        assert!(!is_runnable(&std::env::temp_dir()), "a folder is not a binary");
    }

    #[test]
    fn probe_distinguishes_free_gowa_and_other_process() {
        use std::net::TcpListener;
        // Closed port -> Free.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        assert_eq!(probe_local_gateway(closed_port, ""), Probe::Free);

        // Mock GOWA response -> Gowa.
        let gowa_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let gowa_port = gowa_srv.local_addr().unwrap().port();
        let h1 = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = gowa_srv.accept() {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf);
                let body = r#"{"code":"SUCCESS","results":{"data":[],"pagination":{"total":0}}}"#;
                let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(resp.as_bytes());
            }
        });
        assert_eq!(probe_local_gateway(gowa_port, ""), Probe::Gowa);
        let _ = h1.join();

        // Unrelated HTTP server -> Other (must never be killed or mistaken for GOWA).
        let other_srv = TcpListener::bind("127.0.0.1:0").unwrap();
        let other_port = other_srv.local_addr().unwrap().port();
        let h2 = std::thread::spawn(move || {
            if let Ok((mut sock, _)) = other_srv.accept() {
                let mut buf = [0u8; 512];
                let _ = sock.read(&mut buf);
                let _ = sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello");
            }
        });
        assert_eq!(probe_local_gateway(other_port, ""), Probe::Other);
        let _ = h2.join();
    }
}
