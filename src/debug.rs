use std::{
    backtrace::Backtrace,
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;

use crate::projections::{CommandProgram, ProjectionProgram, ProjectionTerm};

const MAX_LOG_ENTRIES: usize = 500;

struct EventLog {
    entries: Mutex<VecDeque<(u64, String)>>,
    seq: AtomicU64,
}

impl EventLog {
    fn new() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(MAX_LOG_ENTRIES)),
            seq: AtomicU64::new(0),
        }
    }

    fn push(&self, line: String) {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut entries = self.entries.lock().unwrap();
        if entries.len() >= MAX_LOG_ENTRIES {
            entries.pop_front();
        }
        entries.push_back((seq, line));
        crate::projections::wake_watchers();
    }

    fn since(&self, after_seq: u64) -> (u64, Vec<String>) {
        let entries = self.entries.lock().unwrap();
        let mut latest = after_seq;
        let mut out = Vec::new();
        for (seq, line) in entries.iter() {
            if *seq > after_seq {
                latest = *seq;
                out.push(line.clone());
            }
        }
        (latest, out)
    }
}

static DEBUG_LOG: OnceLock<EventLog> = OnceLock::new();
static SERVER_TRACE_LOG: OnceLock<EventLog> = OnceLock::new();

fn debug_log() -> &'static EventLog {
    DEBUG_LOG.get_or_init(EventLog::new)
}

fn server_trace_log() -> &'static EventLog {
    SERVER_TRACE_LOG.get_or_init(EventLog::new)
}

pub fn log_debug_event(event: impl Into<String>) {
    let seq = debug_log().seq.load(Ordering::Relaxed) + 1;
    debug_log().push(format!("#{seq:<4} {}", event.into()));
}

pub fn log_server_trace(request: &str, response: &str, latency: Duration) {
    let ms = latency.as_secs_f64() * 1000.0;
    server_trace_log().push(format!(
        "\x1b[36m{ms:>8.2} ms\x1b[0m  \x1b[33m{request}\x1b[0m → \x1b[32m{response}\x1b[0m"
    ));
}

#[cfg(test)]
pub fn recent_debug_events_since(after_seq: u64) -> (u64, Vec<String>) {
    debug_log().since(after_seq)
}

fn stream_log(log: &EventLog, title: &str, mut stream: UnixStream, closed: &AtomicBool) {
    let _ = write!(stream, "\x1b]2;{title}\x07");
    let _ = stream.flush();

    let mut last_seq = 0u64;
    let mut watcher = crate::projections::watcher_seq();
    while !closed.load(Ordering::Acquire) {
        let (next_seq, lines) = log.since(last_seq);
        if !lines.is_empty() {
            for line in lines {
                if stream.write_all(line.as_bytes()).is_err() || stream.write_all(b"\r\n").is_err()
                {
                    return;
                }
            }
            if stream.flush().is_err() {
                return;
            }
            last_seq = next_seq;
        }
        watcher = crate::projections::wait_watchers(watcher, Duration::from_millis(250));
    }
}

pub struct ServerDebug;

impl ProjectionProgram for ServerDebug {
    fn label(&self) -> &str {
        "Server Debug"
    }

    fn program(&self) -> &str {
        "__harp_server_debug__"
    }

    fn launch(&self, cols: u16, rows: u16, _cwd: &Path) -> Result<ProjectionTerm> {
        ProjectionTerm::with_builtin(cols, rows, "Server Debug", |stream, closed| {
            stream_log(server_trace_log(), "Server Debug", stream, closed);
        })
    }
}

pub struct DebugLog;

impl ProjectionProgram for DebugLog {
    fn label(&self) -> &str {
        "Debug Log"
    }

    fn program(&self) -> &str {
        "__harp_debug_log__"
    }

    fn launch(&self, cols: u16, rows: u16, _cwd: &Path) -> Result<ProjectionTerm> {
        ProjectionTerm::with_builtin(cols, rows, "Debug Log", |stream, closed| {
            stream_log(debug_log(), "Debug Log", stream, closed);
        })
    }
}

pub fn builtins() -> &'static [&'static dyn ProjectionProgram] {
    &[&ServerDebug, &DebugLog]
}

/// Resolves any program string polymorphically to either a registered builtin
/// or an external terminal command.
pub fn launch_program(program: &str, cols: u16, rows: u16, cwd: &Path) -> Result<ProjectionTerm> {
    if let Some(&builtin) = builtins().iter().find(|b| b.program() == program) {
        return builtin.launch(cols, rows, cwd);
    }
    CommandProgram {
        label: program,
        program,
    }
    .launch(cols, rows, cwd)
}

const MAX_CRASH_LOG_BYTES: u64 = 1024 * 1024;
static CRASH_LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static PANIC_HOOK_INSTALLED: OnceLock<()> = OnceLock::new();

pub fn crash_log_path() -> PathBuf {
    if let Some(path) = std::env::var_os("HARP_CRASH_LOG").filter(|p| !p.is_empty()) {
        return PathBuf::from(path);
    }
    if let Some(state_home) = std::env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(state_home).join("harp").join("crash.log");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("harp")
            .join("crash.log");
    }
    std::env::temp_dir().join("harp-crash.log")
}

/// Opens `crash.log` for appending, creating parent directories and rotating
/// the previous log to `crash.log.1` when it exceeds `MAX_CRASH_LOG_BYTES`.
pub fn open_crash_log_append() -> io::Result<File> {
    open_crash_log_at(&crash_log_path())
}

fn open_crash_log_at(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    if let Ok(meta) = fs::metadata(path)
        && meta.len() >= MAX_CRASH_LOG_BYTES
    {
        let rotated = path.with_extension("log.1");
        let _ = fs::rename(path, rotated);
    }
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

pub fn log_crash_event(role: &str, message: &str) {
    let lock = CRASH_LOG_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut file) = open_crash_log_append() else {
        return;
    };
    let ts = format_utc_timestamp(SystemTime::now());
    let pid = std::process::id();
    let _ = writeln!(file, "[{ts}] [{role} pid={pid}] {message}");
    let _ = file.flush();
}

pub fn install_crash_panic_hook(role: &'static str) {
    PANIC_HOOK_INSTALLED.get_or_init(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let thread_name = thread.name().unwrap_or("<unnamed>");
            let location = info
                .location()
                .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
                .unwrap_or_else(|| "<unknown>".to_string());
            let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = info.payload().downcast_ref::<String>() {
                s.clone()
            } else {
                "<non-string panic payload>".to_string()
            };
            let backtrace = Backtrace::force_capture();
            log_crash_event(
                role,
                &format!(
                    "PANIC on thread '{thread_name}' at {location}: {payload}\n{backtrace}"
                ),
            );
            prev(info);
        }));
    });
}

fn format_utc_timestamp(now: SystemTime) -> String {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// Converts days since 1970-01-01 to `(year, month, day)` in the proleptic
/// Gregorian calendar (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_log_records_events_incrementally() {
        let (seq_before, _) = recent_debug_events_since(0);
        log_debug_event("title received (OSC 0/2): \"hello\"");
        let (seq_after, events) = recent_debug_events_since(seq_before);
        assert!(seq_after > seq_before);
        assert!(
            events
                .iter()
                .any(|e| e.contains("title received (OSC 0/2): \"hello\""))
        );
    }

    #[test]
    fn utc_timestamp_formats_unix_epoch_correctly() {
        assert_eq!(format_utc_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
        let sample = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(format_utc_timestamp(sample), "2023-11-14 22:13:20 UTC");
    }

    #[test]
    fn open_crash_log_rotates_when_oversized() {
        let dir = std::env::temp_dir().join(format!("harp-crash-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("crash.log");
        {
            let mut file = open_crash_log_at(&path).unwrap();
            file.write_all(&vec![b'x'; MAX_CRASH_LOG_BYTES as usize])
                .unwrap();
        }
        {
            let mut file = open_crash_log_at(&path).unwrap();
            writeln!(file, "fresh entry").unwrap();
        }
        assert!(dir.join("crash.log.1").exists());
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current, "fresh entry\n");
        let _ = fs::remove_dir_all(&dir);
    }
}
