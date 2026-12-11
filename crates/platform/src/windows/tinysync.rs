//! Windows IPC and headless single-shot runner for TinySync.
//!
//! - Never auto-launches a resident background daemon when TinySync is closed.
//! - Uses `WaitNamedPipeW` to probe `\\.\pipe\TinySync.Ipc.<SID>` without consuming an accept slot.
//! - When `TinySync.App` is running, commands and live progress travel over the Named Pipe.
//! - When `TinySync.App` is closed and the user explicitly initiates an action (such as downloading
//!   an online-only placeholder or clicking "Sync now"), runs `TinySync.exe --oneshot-rpc` with
//!   `CREATE_NO_WINDOW`, streaming progress lines and exiting immediately when finished.

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use arke_core::folder_handler::Registry as _;
use arke_core::tinysync::{InstallInfo, RpcEnvelope, RpcRequest, SyncProgressDto};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT};
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::core::PCWSTR;

use crate::paths;
use crate::windows::registry::UserRegistry;

/// How long we wait when the named pipe exists but all server instances are momentarily busy.
const PIPE_BUSY_WAIT: Duration = Duration::from_millis(300);

/// Named pipe path `\\.\pipe\TinySync.Ipc.<sid>` for the current user (`RpcProtocol.cs`).
pub fn pipe_path(user_sid: Option<&str>) -> String {
    let fallback;
    let id = if let Some(sid) = user_sid.filter(|s| !s.is_empty()) {
        sid
    } else {
        fallback = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_owned());
        &fallback
    };
    format!(r"\\.\pipe\TinySync.Ipc.{id}")
}

/// Non-blocking check whether `TinySync.App` is currently listening on `pipe`.
pub fn daemon_running(pipe: &str) -> bool {
    let wide = arke_core::wide(pipe);
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 buffer for the duration of the call.
    let res = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 1) };
    if res.as_bool() {
        return true;
    }
    let last = io::Error::last_os_error();
    match last.raw_os_error() {
        Some(code) if code == ERROR_FILE_NOT_FOUND.0.cast_signed() => false,
        Some(code)
            if code == ERROR_SEM_TIMEOUT.0.cast_signed()
                || code == ERROR_PIPE_BUSY.0.cast_signed() =>
        {
            true
        }
        _ => false,
    }
}

/// Locates `TinySync.exe` on disk without starting any process.
pub fn discover_app_exe() -> Option<PathBuf> {
    if let Some(install_path) = paths::tinysync_install_file()
        && let Ok(bytes) = std::fs::read(&install_path)
    {
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        if let Ok(info) = serde_json::from_slice::<InstallInfo>(bytes)
            && let Some(exe) = info.app_exe_path.filter(|p| p.is_file())
        {
            return Some(exe);
        }
    }

    // Fallback 1: per-user placeholder registration `HKCU\Software\Classes\TinySync.Placeholder\DefaultIcon`.
    if let Ok(Some(val)) =
        UserRegistry.read(r"Software\Classes\TinySync.Placeholder\DefaultIcon", "")
        && let Some(icon) = val.as_sz()
    {
        let cleaned = icon
            .split(',')
            .next()
            .unwrap_or(&icon)
            .trim()
            .trim_matches('"');
        if !cleaned.is_empty() {
            let candidate = PathBuf::from(cleaned);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // Fallback 2: beside `arke.exe` or inside a workspace/published `TinySync` subfolder.
    if let Ok(arke_exe) = std::env::current_exe()
        && let Some(dir) = arke_exe.parent()
    {
        for rel in [
            "TinySync.exe",
            r"TinySync\TinySync.exe",
            r"TinySync\publish\app\TinySync.exe",
        ] {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Starts `TinySync.exe --minimized` as an independent background tray daemon when explicitly
/// requested by the user.
pub fn start_daemon_minimized() -> io::Result<()> {
    let exe = discover_app_exe().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "TinySync.exe could not be located on this PC",
        )
    })?;
    let _child = Command::new(exe)
        .arg("--minimized")
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

fn open_pipe_rw(pipe: &str, wait: Duration) -> io::Result<std::fs::File> {
    let deadline = Instant::now() + wait;
    loop {
        let opened = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_IDENTIFICATION.0)
            .open(pipe);
        match opened {
            Ok(file) => return Ok(file),
            Err(err) if err.raw_os_error() == Some(ERROR_PIPE_BUSY.0.cast_signed()) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TinySync IPC pipe busy",
                    ));
                }
                let ms = u32::try_from(left.as_millis()).unwrap_or(u32::MAX).max(1);
                let wide = arke_core::wide(pipe);
                // SAFETY: `wide` is a NUL-terminated UTF-16 string valid for the call.
                let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), ms) };
            }
            Err(err) => return Err(err),
        }
    }
}

/// Subscribes to live pair state changes while `TinySync.App` is running. Returns `NotFound`
/// immediately when `TinySync.App` is not running, and returns `Ok(())` when the pipe closes.
pub fn subscribe_live(
    pipe: &str,
    stop: &AtomicBool,
    mut on_event: impl FnMut(RpcEnvelope),
) -> io::Result<()> {
    let mut writer = open_pipe_rw(pipe, PIPE_BUSY_WAIT)?;
    let reader_file = writer.try_clone()?;
    let req = RpcRequest {
        id: "sub".to_owned(),
        cmd: "subscribe".to_owned(),
        ..RpcRequest::default()
    };
    let mut line = serde_json::to_string(&req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()?;

    let mut reader = BufReader::new(reader_file);
    let mut buf = String::new();
    while !stop.load(Ordering::Relaxed) {
        buf.clear();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) {
            on_event(env);
        }
    }
    Ok(())
}

/// Executes an RPC command against the running `TinySync.App` Named Pipe if online, otherwise
/// runs a single-shot headless `TinySync.exe --oneshot-rpc` process that exits immediately on
/// completion without leaving any background daemon.
pub fn call_rpc_streaming(
    pipe: &str,
    req: &RpcRequest,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(SyncProgressDto),
) -> io::Result<RpcEnvelope> {
    match open_pipe_rw(pipe, PIPE_BUSY_WAIT) {
        Ok(file) => call_over_pipe(pipe, file, req, cancel, &mut on_progress),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            call_over_oneshot(req, cancel, &mut on_progress)
        }
        Err(err) => Err(err),
    }
}

fn send_pipe_cancel(pipe: &str, pair_id: Option<&str>) {
    if let Ok(mut file) = open_pipe_rw(pipe, Duration::from_millis(100)) {
        let cancel_req = RpcRequest {
            id: "cancel".to_owned(),
            cmd: "cancel".to_owned(),
            pair_id: pair_id.map(str::to_owned),
            ..RpcRequest::default()
        };
        if let Ok(mut payload) = serde_json::to_string(&cancel_req) {
            payload.push('\n');
            let _ = file.write_all(payload.as_bytes());
            let _ = file.flush();
        }
    }
}

fn call_over_pipe(
    pipe: &str,
    mut writer: std::fs::File,
    req: &RpcRequest,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut impl FnMut(SyncProgressDto),
) -> io::Result<RpcEnvelope> {
    let reader_file = writer.try_clone()?;
    let mut payload = serde_json::to_string(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.push('\n');
    writer.write_all(payload.as_bytes())?;
    writer.flush()?;

    let done = Arc::new(AtomicBool::new(false));
    let done_watch = Arc::clone(&done);
    let cancel_watch = Arc::clone(cancel);
    let pipe_owned = pipe.to_owned();
    let pair_id = req.pair_id.clone();
    crate::spawn_thread("tinysync-rpc-cancel", move || {
        while !done_watch.load(Ordering::Relaxed) {
            if cancel_watch.load(Ordering::Relaxed) {
                send_pipe_cancel(&pipe_owned, pair_id.as_deref());
                return;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    });

    let mut reader = BufReader::new(reader_file);
    let mut buf = String::new();
    let mut final_env = None;
    loop {
        buf.clear();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) else {
            continue;
        };
        if env.event.eq_ignore_ascii_case("progress") {
            if let Some(prog) = env.progress {
                on_progress(prog);
            }
        } else if env.event.eq_ignore_ascii_case("result") {
            final_env = Some(env);
            break;
        }
    }
    done.store(true, Ordering::Relaxed);
    final_env.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "TinySync IPC closed before result",
        )
    })
}

fn call_over_oneshot(
    req: &RpcRequest,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut impl FnMut(SyncProgressDto),
) -> io::Result<RpcEnvelope> {
    let exe = discover_app_exe().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "TinySync.exe could not be located on this PC",
        )
    })?;
    let mut child = Command::new(exe)
        .arg("--oneshot-rpc")
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing oneshot stdin"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing oneshot stdout"))?;

    let mut payload = serde_json::to_string(req)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    payload.push('\n');
    stdin.write_all(payload.as_bytes())?;
    stdin.flush()?;

    let done = Arc::new(AtomicBool::new(false));
    let done_watch = Arc::clone(&done);
    let cancel_watch = Arc::clone(cancel);
    crate::spawn_thread("tinysync-oneshot-cancel", move || {
        while !done_watch.load(Ordering::Relaxed) {
            if cancel_watch.load(Ordering::Relaxed) {
                let _ = stdin.write_all(b"{\"Id\":\"cancel\",\"Cmd\":\"cancel\"}\n");
                let _ = stdin.flush();
                return;
            }
            std::thread::sleep(Duration::from_millis(80));
        }
    });

    let mut reader = BufReader::new(stdout);
    let mut buf = String::new();
    let mut final_env = None;
    loop {
        buf.clear();
        let n = reader.read_line(&mut buf)?;
        if n == 0 {
            break;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(env) = serde_json::from_str::<RpcEnvelope>(trimmed) else {
            continue;
        };
        if env.event.eq_ignore_ascii_case("progress") {
            if let Some(prog) = env.progress {
                on_progress(prog);
            }
        } else if env.event.eq_ignore_ascii_case("result") {
            final_env = Some(env);
        }
    }
    done.store(true, Ordering::Relaxed);
    let _ = child.wait();
    final_env.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "TinySync oneshot exited without a result",
        )
    })
}

/// Checks whether `<pair_left>\.tinysync\versions\<pair_id>` has any saved version subfolders/files
/// for `rel_path` (`""` = pair root) and returns the best directory inside `.tinysync\versions` to
/// open in a new tab.
pub fn versions_dir_for(pair_left: &Path, pair_id: &str, rel_path: &str) -> Option<PathBuf> {
    let pair_versions = pair_left
        .join(arke_core::tinysync::META_DIR)
        .join("versions")
        .join(pair_id.trim());
    let entries = std::fs::read_dir(&pair_versions).ok()?;
    let rel_clean = rel_path.trim_matches(['\\', '/']);
    let mut stamps: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    if stamps.is_empty() {
        return None;
    }
    stamps.sort();
    if rel_clean.is_empty() {
        return Some(pair_versions);
    }
    // Find the most recent run-stamp directory containing this relative file or folder.
    for stamp in stamps.into_iter().rev() {
        let target = stamp.join(rel_clean);
        if target.is_dir() {
            return Some(target);
        }
        if target.is_file() {
            return target.parent().map(Path::to_path_buf);
        }
    }
    None
}
