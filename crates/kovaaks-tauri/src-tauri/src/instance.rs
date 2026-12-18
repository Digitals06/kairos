//! Single-instance guard and launch-argument routing.
//!
//! The taskbar jump list launches `kairos.exe` with `--launch-kovaaks` or
//! `--open-benchmark <id>`. A second launch must not start a second app (two
//! processes would fight over the SQLite write lock): it hands its arguments
//! to the running instance over a loopback socket and exits. The first launch
//! runs its arguments after setup.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

/// What a command line asks the app to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchAction {
    LaunchKovaaks,
    OpenBenchmark(i64),
}

/// Parse the recognised launch flags from an argument list (without argv[0]).
pub fn parse_launch_action<I, S>(args: I) -> Option<LaunchAction>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let arg = arg.as_ref();
        if arg == "--launch-kovaaks" {
            return Some(LaunchAction::LaunchKovaaks);
        }
        if arg == "--open-benchmark" {
            let id = iter.next()?.as_ref().parse::<i64>().ok()?;
            return Some(LaunchAction::OpenBenchmark(id));
        }
    }
    None
}

/// How a parsed launch action is routed by the app shell (kept pure so the
/// parser + dispatch table are testable without a running Tauri app).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchRoute {
    OpenKovaaks,
    ShowBenchmark(i64),
}

pub fn route_launch(action: &LaunchAction) -> LaunchRoute {
    match action {
        LaunchAction::LaunchKovaaks => LaunchRoute::OpenKovaaks,
        LaunchAction::OpenBenchmark(id) => LaunchRoute::ShowBenchmark(*id),
    }
}

/// Result of claiming the single-instance role at startup.
pub enum InstanceClaim {
    /// First instance: keep the listener and serve later launches.
    Primary(Option<TcpListener>),
    /// Another instance is already running and received our arguments.
    Secondary,
}

/// Decide whether this process is the primary instance. A secondary launch
/// sends its argv to the primary and returns immediately.
pub fn claim(port_file: &Path, args: &[String]) -> InstanceClaim {
    #[cfg(windows)]
    if mutex_already_exists() {
        if let Err(e) = send_args(port_file, args) {
            eprintln!("single-instance handoff failed: {e}");
        }
        return InstanceClaim::Secondary;
    }

    match TcpListener::bind(("127.0.0.1", 0)) {
        Ok(listener) => {
            if let Ok(addr) = listener.local_addr() {
                if let Err(e) = std::fs::write(port_file, addr.port().to_string()) {
                    eprintln!("single-instance port file write failed: {e}");
                }
            }
            InstanceClaim::Primary(Some(listener))
        }
        Err(e) => {
            eprintln!("single-instance listener unavailable: {e}");
            InstanceClaim::Primary(None)
        }
    }
}

/// Accept connections from later launches until the process exits.
pub fn serve(listener: TcpListener, app: tauri::AppHandle) {
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let app = app.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(&stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        return;
                    }
                    let args: Vec<String> = serde_json::from_str(line.trim()).unwrap_or_default();
                    let action = parse_launch_action(&args);
                    crate::dispatch_instance_action(&app, action);
                    let _ = (&stream).write_all(b"ok\n");
                });
            }
            Err(e) => eprintln!("single-instance accept failed: {e}"),
        }
    }
}

/// Send argv to the running instance and wait briefly for its ack.
fn send_args(port_file: &Path, args: &[String]) -> std::io::Result<()> {
    let payload = serde_json::to_string(args)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_err: Option<std::io::Error> = None;
    while Instant::now() < deadline {
        let port = std::fs::read_to_string(port_file)
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok());
        if let Some(port) = port {
            let addr = SocketAddr::from(([127, 0, 0, 1], port));
            match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
                Ok(mut stream) => {
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    stream.write_all(payload.as_bytes())?;
                    stream.write_all(b"\n")?;
                    stream.flush()?;
                    let mut ack = [0u8; 2];
                    let _ = stream.read(&mut ack);
                    return Ok(());
                }
                Err(e) => last_err = Some(e),
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotConnected, "no listening instance")
    }))
}

/// Create (and keep alive for the process lifetime) a session-scoped named
/// mutex. Returns true when another process already owns it.
#[cfg(windows)]
fn mutex_already_exists() -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{GetLastError, SetLastError, ERROR_ALREADY_EXISTS, NO_ERROR};
    use windows::Win32::System::Threading::CreateMutexW;

    let name: Vec<u16> = "Local\\KairosSingleInstance"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe { SetLastError(NO_ERROR) };
    match unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) } {
        Ok(_handle) => {
            // HANDLE has no Drop: leaving it open until process exit is what
            // keeps the mutex alive for later launches.
            let code = unsafe { GetLastError() };
            code == ERROR_ALREADY_EXISTS
        }
        Err(e) => {
            eprintln!("single-instance mutex unavailable: {e}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launch_kovaaks_flag() {
        assert_eq!(
            parse_launch_action(["--launch-kovaaks"]),
            Some(LaunchAction::LaunchKovaaks)
        );
    }

    #[test]
    fn parses_open_benchmark_with_id() {
        assert_eq!(
            parse_launch_action(["--open-benchmark", "2843"]),
            Some(LaunchAction::OpenBenchmark(2843))
        );
        assert_eq!(
            parse_launch_action(["--open-benchmark", "-13"]),
            Some(LaunchAction::OpenBenchmark(-13))
        );
    }

    #[test]
    fn rejects_missing_or_bad_benchmark_id() {
        assert_eq!(parse_launch_action(["--open-benchmark"]), None);
        assert_eq!(parse_launch_action(["--open-benchmark", "abc"]), None);
        assert_eq!(parse_launch_action(["--unknown", "value"]), None);
    }

    #[test]
    fn routes_each_action_to_its_effect() {
        assert_eq!(
            route_launch(&LaunchAction::LaunchKovaaks),
            LaunchRoute::OpenKovaaks
        );
        assert_eq!(
            route_launch(&LaunchAction::OpenBenchmark(2843)),
            LaunchRoute::ShowBenchmark(2843)
        );
    }
}
