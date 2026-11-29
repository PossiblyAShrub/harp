//! Terminal clipboard integration (Kitty `OSC 5522` with `OSC 52` fallback).
//!
//! Harp talks to the system clipboard exclusively through terminal escape
//! protocols so clipboard operations work identically locally, over `ssh -t`,
//! and across `harp --ssh` tunnels:
//! - When the host terminal advertises Kitty's extended clipboard protocol
//!   (`CSI ? 5522 $ p` -> `Ps = 1 | 2`), Harp writes via `OSC 5522`.
//! - Otherwise Harp falls back to `OSC 52` (`ESC ] 52 ; c ; <base64> BEL`).
//!
//! Because Kitty replies to `OSC 5522` writes with `OSC 5522 ; ... status=DONE`
//! on the terminal's input stream—and `crossterm` does not parse `OSC` inputs—
//! [`StdinOscFilterGuard`] interposes a raw PTY shim on `STDIN_FILENO` that
//! strips terminal `OSC 52` / `OSC 5522` responses before `crossterm` reads.

use std::{
    io::{self, Write},
    process::Command,
    sync::atomic::{AtomicU8, Ordering},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

/// Maximum raw byte size per `OSC 5522` `wdata` packet mandated by the Kitty
/// clipboard specification (4096 bytes *before* base64 encoding).
pub const OSC5522_CHUNK_BYTES: usize = 4096;

/// Base64 encoding of `"text/plain"`.
const MIME_TEXT_PLAIN_B64: &str = "dGV4dC9wbGFpbg==";

/// Terminal clipboard write protocol selected for the current client session.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum ClipboardProtocol {
    /// Standard XTerm clipboard sequence: `ESC ] 52 ; c ; <base64> BEL`.
    #[default]
    Osc52,
    /// Kitty's extended clipboard sequence (`OSC 5522`).
    KittyOsc5522,
}

static ACTIVE_PROTOCOL: AtomicU8 = AtomicU8::new(0);

/// Sets the process-wide clipboard protocol detected from the host terminal.
pub fn set_clipboard_protocol(protocol: ClipboardProtocol) {
    let tag = match protocol {
        ClipboardProtocol::Osc52 => 0,
        ClipboardProtocol::KittyOsc5522 => 1,
    };
    ACTIVE_PROTOCOL.store(tag, Ordering::Release);
}

/// Returns the active clipboard protocol for this client process.
pub fn active_clipboard_protocol() -> ClipboardProtocol {
    match ACTIVE_PROTOCOL.load(Ordering::Acquire) {
        1 => ClipboardProtocol::KittyOsc5522,
        _ => ClipboardProtocol::Osc52,
    }
}

/// Capabilities discovered from the host terminal before entering the TUI.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct TerminalCapabilities {
    /// Character cell dimensions `(width_px, height_px)` from `CSI 16 t`.
    pub cell_px: Option<(u16, u16)>,
    /// Clipboard protocol supported by the host terminal.
    pub clipboard: ClipboardProtocol,
}

/// Queries the controlling terminal for cell pixel dimensions (`CSI 16 t`) and
/// Kitty `OSC 5522` clipboard support (`CSI ? 5522 $ p`), terminated by a
/// Primary Device Attributes request (`CSI c`) so the probe completes as soon
/// as the terminal finishes replying rather than waiting out a fixed timeout.
pub fn query_terminal_capabilities() -> TerminalCapabilities {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};

        let Ok(mut tty) = std::fs::OpenOptions::new().read(true).open("/dev/tty") else {
            return TerminalCapabilities::default();
        };
        unsafe {
            libc::fcntl(tty.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK);
        }

        let _ = crossterm::terminal::enable_raw_mode();
        let caps = (|| {
            let mut stdout = io::stdout();
            if stdout.write_all(b"\x1b[16t\x1b[?5522$p\x1b[c").is_err() || stdout.flush().is_err() {
                return TerminalCapabilities::default();
            }

            let mut buf = Vec::with_capacity(128);
            let mut chunk = [0u8; 128];
            let start = Instant::now();
            loop {
                let (caps, saw_da1) = parse_terminal_capabilities(&buf);
                if saw_da1 || start.elapsed() > Duration::from_millis(300) {
                    return caps;
                }
                match tty.read(&mut chunk) {
                    Ok(0) => return caps,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return caps,
                }
            }
        })();
        let _ = crossterm::terminal::disable_raw_mode();
        caps
    }
    #[cfg(not(unix))]
    {
        TerminalCapabilities::default()
    }
}

/// Parses `CSI 6 ; <h> ; <w> t` (cell pixel size), `CSI ? 5522 ; <Ps> $ y`
/// (Kitty clipboard DECRPM), and `CSI ? ... c` (Primary DA sentinel) from
/// `buf`. Returns `(capabilities, saw_primary_da)`.
pub fn parse_terminal_capabilities(buf: &[u8]) -> (TerminalCapabilities, bool) {
    let mut caps = TerminalCapabilities::default();
    let mut saw_da1 = false;
    let mut i = 0;

    while i + 2 < buf.len() {
        if buf[i] != 0x1b || buf[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let params_start = i + 2;
        let mut j = params_start;
        while j < buf.len() && !(0x40..=0x7e).contains(&buf[j]) {
            j += 1;
        }
        if j >= buf.len() {
            break;
        }
        let params = &buf[params_start..j];
        let final_byte = buf[j];

        match final_byte {
            b't' if params.starts_with(b"6;") => {
                let mut parts = params[2..].split(|&b| b == b';');
                if let (Some(h), Some(w)) = (
                    parts.next().and_then(parse_u16),
                    parts.next().and_then(parse_u16),
                ) && w > 0
                    && h > 0
                {
                    caps.cell_px = Some((w, h));
                }
            }
            b'y' if params.starts_with(b"?5522;") && params.ends_with(b"$") => {
                let ps_bytes = &params[6..params.len() - 1];
                if let Some(ps) = parse_u16(ps_bytes)
                    && matches!(ps, 1..=3)
                {
                    caps.clipboard = ClipboardProtocol::KittyOsc5522;
                }
            }
            b'c' if params.starts_with(b"?") => {
                saw_da1 = true;
            }
            _ => {}
        }

        i = j + 1;
    }

    (caps, saw_da1)
}

fn parse_u16(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// Sanitizes text about to be injected into a terminal, mirroring what kitty's
/// "sanitize" paste action does: escape sequences (CSI/OSC/DCS and friends)
/// and control codes are discarded so the clipboard can't drive the shell.
/// Newline, tab and CR are preserved.
pub fn sanitize_for_paste(text: &str) -> String {
    #[derive(Copy, Clone, Eq, PartialEq)]
    enum Esc {
        /// After a lone ESC; the next character decides the sequence type.
        Prefix,
        /// Inside a multi-character escape sequence.
        Sequence,
    }

    let mut out = String::with_capacity(text.len());
    let mut esc: Option<Esc> = None;

    for c in text.chars() {
        match esc {
            Some(Esc::Prefix) => {
                if c == '\x1b' {
                    continue;
                }
                if matches!(c, '\n' | '\r' | '\t') {
                    esc = None;
                    out.push(c);
                } else if matches!(c, '[' | ']' | 'P' | '^' | '_') {
                    esc = Some(Esc::Sequence);
                } else if ('\x40'..='\x7e').contains(&c) {
                    esc = None;
                } else {
                    esc = Some(Esc::Sequence);
                }
            }
            Some(Esc::Sequence) => match c {
                c if ('\x40'..='\x7e').contains(&c) || c == '\x07' => {
                    esc = None;
                }
                '\x1b' => esc = Some(Esc::Prefix),
                c if matches!(c, '\n' | '\r' | '\t') => {
                    esc = None;
                    out.push(c);
                }
                _ => {}
            },
            None => match c {
                '\x1b' => esc = Some(Esc::Prefix),
                c if matches!(c, '\n' | '\r' | '\t') => out.push(c),
                c if c.is_control() => {}
                c => out.push(c),
            },
        }
    }
    out
}

/// Reads the current OS clipboard contents for `v` paste in Managing mode, if
/// a local helper is available. (Terminal paste shortcuts like Ctrl+Shift+V
/// bypass this entirely via bracketed paste.)
pub fn clipboard_get() -> Option<String> {
    const TOOLS: &[(&str, &[&str])] = &[
        ("wl-paste", &[]),
        ("xclip", &["-o", "-selection", "clipboard"]),
        ("xsel", &["-o", "--clipboard"]),
        ("pbpaste", &[]),
        ("termux-clipboard-get", &[]),
    ];
    for (tool, args) in TOOLS {
        let Ok(output) = Command::new(tool).args(*args).output() else {
            continue;
        };
        if output.status.success() && !output.stdout.is_empty() {
            return Some(String::from_utf8_lossy(&output.stdout).into_owned());
        }
    }
    None
}

/// Writes `text` to the terminal clipboard using the active protocol detected
/// at startup (Kitty `OSC 5522` when supported, `OSC 52` fallback otherwise).
pub fn clipboard_set(text: &str) {
    clipboard_set_with(text, active_clipboard_protocol());
}

/// Writes `text` to stdout using the specified [`ClipboardProtocol`].
pub fn clipboard_set_with(text: &str, protocol: ClipboardProtocol) {
    let payload = encode_clipboard_write(text, protocol);
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(&payload);
    let _ = stdout.flush();
}

/// Encodes a clipboard write sequence for `text` using `protocol`.
pub fn encode_clipboard_write(text: &str, protocol: ClipboardProtocol) -> Vec<u8> {
    match protocol {
        ClipboardProtocol::Osc52 => encode_osc52_write(text.as_bytes()),
        ClipboardProtocol::KittyOsc5522 => encode_osc5522_write(text.as_bytes()),
    }
}

/// Encodes an `OSC 52` clipboard write (`ESC ] 52 ; c ; <base64> BEL`).
pub fn encode_osc52_write(bytes: &[u8]) -> Vec<u8> {
    let encoded = BASE64.encode(bytes);
    let mut out = Vec::with_capacity(7 + encoded.len() + 1);
    out.extend_from_slice(b"\x1b]52;c;");
    out.extend_from_slice(encoded.as_bytes());
    out.push(0x07);
    out
}

/// Encodes a Kitty `OSC 5522` clipboard write transaction (`text/plain`),
/// splitting payloads into `<= 4096`-byte pre-base64 chunks as required by the
/// Kitty specification.
pub fn encode_osc5522_write(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\x1b]5522;type=write\x1b\\");
    if bytes.is_empty() {
        out.extend_from_slice(b"\x1b]5522;type=wdata:mime=");
        out.extend_from_slice(MIME_TEXT_PLAIN_B64.as_bytes());
        out.extend_from_slice(b";\x1b\\");
    } else {
        for chunk in bytes.chunks(OSC5522_CHUNK_BYTES) {
            let encoded = BASE64.encode(chunk);
            out.extend_from_slice(b"\x1b]5522;type=wdata:mime=");
            out.extend_from_slice(MIME_TEXT_PLAIN_B64.as_bytes());
            out.push(b';');
            out.extend_from_slice(encoded.as_bytes());
            out.extend_from_slice(b"\x1b\\");
        }
    }
    out.extend_from_slice(b"\x1b]5522;type=wdata\x1b\\");
    out
}

/// Streaming byte filter that strips incoming `OSC 52` and `OSC 5522`
/// responses from the host terminal's input stream while passing all other
/// input bytes (keys, CSI-u, mouse events, bracketed paste) untouched.
pub struct OscInputFilter {
    state: OscFilterState,
}

enum OscFilterState {
    Normal,
    /// Saw a lone `ESC`; waiting to see if `]` follows.
    SawEsc,
    /// Saw `ESC ]`; collecting up to 5 prefix bytes to check for `52;` / `5522;`.
    OscPrefix(Vec<u8>),
    /// Confirmed `OSC 52` or `OSC 5522`; discarding until `BEL` or `ST` (`ESC \`).
    DiscardOsc {
        saw_esc: bool,
    },
}

impl Default for OscInputFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl OscInputFilter {
    pub fn new() -> Self {
        Self {
            state: OscFilterState::Normal,
        }
    }

    /// Returns `true` when the filter is holding an incomplete prefix (`ESC` or
    /// `ESC ] ...`) or actively discarding an in-flight `OSC 52`/`5522` frame.
    pub fn is_pending(&self) -> bool {
        !matches!(self.state, OscFilterState::Normal)
    }

    /// Returns `true` when the filter is inside a confirmed `OSC 52`/`5522`
    /// sequence and waiting for its `BEL` or `ST` terminator.
    pub fn in_osc(&self) -> bool {
        matches!(self.state, OscFilterState::DiscardOsc { .. })
    }

    /// Feeds raw terminal input bytes and appends non-clipboard-OSC bytes to `out`.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<u8>) {
        for &b in bytes {
            match std::mem::replace(&mut self.state, OscFilterState::Normal) {
                OscFilterState::Normal => {
                    if b == 0x1b {
                        self.state = OscFilterState::SawEsc;
                    } else {
                        out.push(b);
                    }
                }
                OscFilterState::SawEsc => {
                    if b == b']' {
                        self.state = OscFilterState::OscPrefix(Vec::with_capacity(5));
                    } else if b == 0x1b {
                        out.push(0x1b);
                        self.state = OscFilterState::SawEsc;
                    } else {
                        out.push(0x1b);
                        out.push(b);
                    }
                }
                OscFilterState::OscPrefix(mut prefix) => {
                    if b == 0x07 {
                        // Short OSC; if not 52/5522, pass through.
                        if !is_clipboard_osc_prefix(&prefix) {
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(&prefix);
                            out.push(0x07);
                        }
                    } else {
                        prefix.push(b);
                        if prefix == b"52;" || prefix == b"5522;" {
                            self.state = OscFilterState::DiscardOsc { saw_esc: false };
                        } else if b"52;".starts_with(&prefix) || b"5522;".starts_with(&prefix) {
                            self.state = OscFilterState::OscPrefix(prefix);
                        } else {
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(&prefix);
                        }
                    }
                }
                OscFilterState::DiscardOsc { saw_esc } => match (saw_esc, b) {
                    (true, b'\\') | (false, 0x07) => {
                        self.state = OscFilterState::Normal;
                    }
                    (_, 0x1b) => {
                        self.state = OscFilterState::DiscardOsc { saw_esc: true };
                    }
                    _ => {
                        self.state = OscFilterState::DiscardOsc { saw_esc: false };
                    }
                },
            }
        }
    }

    /// Flushes any buffered non-OSC prefix (such as a lone `ESC` keypress when
    /// no further bytes arrive within a short poll window).
    pub fn flush_pending_prefix(&mut self, out: &mut Vec<u8>) {
        match std::mem::replace(&mut self.state, OscFilterState::Normal) {
            OscFilterState::Normal => {}
            OscFilterState::SawEsc => out.push(0x1b),
            OscFilterState::OscPrefix(prefix) => {
                out.extend_from_slice(b"\x1b]");
                out.extend_from_slice(&prefix);
            }
            OscFilterState::DiscardOsc { saw_esc } => {
                // Keep discarding until the OSC frame finishes.
                self.state = OscFilterState::DiscardOsc { saw_esc };
            }
        }
    }
}

fn is_clipboard_osc_prefix(prefix: &[u8]) -> bool {
    prefix == b"52"
        || prefix == b"5522"
        || prefix.starts_with(b"52;")
        || prefix.starts_with(b"5522;")
}

/// Interposes a raw PTY on `STDIN_FILENO` for the lifetime of the TUI so
/// `OSC 5522` / `OSC 52` responses emitted by Kitty never reach `crossterm`'s
/// keyboard parser as bogus `Alt+] ...` keystrokes.
///
/// Must be constructed *after* `ratatui` has enabled raw mode on the real TTY
/// and dropped *before* `ratatui` restores terminal modes.
#[cfg(unix)]
pub struct StdinOscFilterGuard {
    saved_stdin: std::os::fd::RawFd,
    stop_write: std::os::fd::RawFd,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(unix)]
impl StdinOscFilterGuard {
    pub fn install() -> Option<Self> {
        use std::ptr;

        unsafe {
            if libc::isatty(libc::STDIN_FILENO) != 1 {
                return None;
            }

            let saved_stdin = libc::dup(libc::STDIN_FILENO);
            if saved_stdin < 0 {
                return None;
            }

            let mut master_fd: libc::c_int = -1;
            let mut slave_fd: libc::c_int = -1;
            if libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            ) != 0
            {
                libc::close(saved_stdin);
                return None;
            }

            let mut raw_ios: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(slave_fd, &mut raw_ios) == 0 {
                libc::cfmakeraw(&mut raw_ios);
                let _ = libc::tcsetattr(slave_fd, libc::TCSANOW, &raw_ios);
            }

            if libc::dup2(slave_fd, libc::STDIN_FILENO) < 0 {
                libc::close(master_fd);
                libc::close(slave_fd);
                libc::close(saved_stdin);
                return None;
            }
            libc::close(slave_fd);

            let mut stop_pipe = [-1; 2];
            if libc::pipe(stop_pipe.as_mut_ptr()) != 0 {
                let _ = libc::dup2(saved_stdin, libc::STDIN_FILENO);
                libc::close(master_fd);
                libc::close(saved_stdin);
                return None;
            }
            let (stop_read, stop_write) = (stop_pipe[0], stop_pipe[1]);

            let real_in = libc::dup(saved_stdin);
            if real_in < 0 {
                let _ = libc::dup2(saved_stdin, libc::STDIN_FILENO);
                libc::close(master_fd);
                libc::close(stop_read);
                libc::close(stop_write);
                libc::close(saved_stdin);
                return None;
            }

            let worker = std::thread::spawn(move || {
                run_osc_filter_pump(real_in, master_fd, stop_read);
                libc::close(real_in);
                libc::close(master_fd);
                libc::close(stop_read);
            });

            Some(Self {
                saved_stdin,
                stop_write,
                worker: Some(worker),
            })
        }
    }
}

#[cfg(unix)]
unsafe fn run_osc_filter_pump(
    real_in: std::os::fd::RawFd,
    master_out: std::os::fd::RawFd,
    stop_read: std::os::fd::RawFd,
) {
    let mut filter = OscInputFilter::new();
    let mut read_buf = [0u8; 1024];
    let mut out_buf = Vec::with_capacity(1024);

    loop {
        let timeout_ms = if filter.in_osc() {
            100
        } else if filter.is_pending() {
            5
        } else {
            -1
        };

        let mut fds = [
            libc::pollfd {
                fd: real_in,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stop_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if rc < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
            break;
        }

        if rc == 0 {
            if filter.in_osc() {
                // Timed out waiting for a malformed OSC terminator; reset cleanly.
                filter = OscInputFilter::new();
            } else {
                out_buf.clear();
                filter.flush_pending_prefix(&mut out_buf);
                if !write_all_fd(master_out, &out_buf) {
                    break;
                }
            }
            continue;
        }

        if fds[0].revents & libc::POLLIN != 0 {
            let n = unsafe {
                libc::read(
                    real_in,
                    read_buf.as_mut_ptr() as *mut libc::c_void,
                    read_buf.len(),
                )
            };
            if n <= 0 {
                if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            out_buf.clear();
            filter.feed(&read_buf[..n as usize], &mut out_buf);
            if !write_all_fd(master_out, &out_buf) {
                break;
            }
        } else if fds[0].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            break;
        }
    }
}

#[cfg(unix)]
fn write_all_fd(fd: std::os::fd::RawFd, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

#[cfg(unix)]
impl Drop for StdinOscFilterGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::write(self.stop_write, b"x".as_ptr() as *const libc::c_void, 1);
            libc::close(self.stop_write);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        unsafe {
            let _ = libc::dup2(self.saved_stdin, libc::STDIN_FILENO);
            libc::close(self.saved_stdin);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_escape_sequences_and_control_codes() {
        assert_eq!(
            sanitize_for_paste("a\x1b[31mb\nc\t\x07d\u{9b}\x00"),
            "ab\nc\td"
        );
        assert_eq!(sanitize_for_paste("héllo world"), "héllo world");
    }

    #[test]
    fn parses_kitty_capabilities_and_fallback() {
        let (caps, done) = parse_terminal_capabilities(b"\x1b[6;20;9t\x1b[?5522;2$y\x1b[?62;52;c");
        assert!(done);
        assert_eq!(caps.cell_px, Some((9, 20)));
        assert_eq!(caps.clipboard, ClipboardProtocol::KittyOsc5522);

        let (caps_unsupported, done) = parse_terminal_capabilities(b"\x1b[?5522;0$y\x1b[?1;2c");
        assert!(done);
        assert_eq!(caps_unsupported.cell_px, None);
        assert_eq!(caps_unsupported.clipboard, ClipboardProtocol::Osc52);

        let (partial, done) = parse_terminal_capabilities(b"\x1b[6;20;9t\x1b[?5522;2");
        assert!(!done);
        assert_eq!(partial.cell_px, Some((9, 20)));
        assert_eq!(partial.clipboard, ClipboardProtocol::Osc52);
    }

    #[test]
    fn encodes_osc52_and_chunked_osc5522_writes() {
        assert_eq!(
            encode_clipboard_write("hello", ClipboardProtocol::Osc52),
            b"\x1b]52;c;aGVsbG8=\x07"
        );

        assert_eq!(
            encode_clipboard_write("hello", ClipboardProtocol::KittyOsc5522),
            b"\x1b]5522;type=write\x1b\\\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;aGVsbG8=\x1b\\\x1b]5522;type=wdata\x1b\\"
        );

        // Verify payloads > 4096 bytes split into multiple RFC 4648 padded chunks.
        let big = "A".repeat(5000);
        let encoded = String::from_utf8(encode_clipboard_write(
            &big,
            ClipboardProtocol::KittyOsc5522,
        ))
        .unwrap();
        let packets: Vec<&str> = encoded.split("\x1b\\").filter(|s| !s.is_empty()).collect();
        assert_eq!(packets.len(), 4);
        assert_eq!(packets[0], "\x1b]5522;type=write");
        assert!(packets[1].starts_with("\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;"));
        assert!(packets[2].starts_with("\x1b]5522;type=wdata:mime=dGV4dC9wbGFpbg==;"));
        assert_eq!(packets[3], "\x1b]5522;type=wdata");

        let mut decoded = Vec::new();
        for pkt in &packets[1..3] {
            let b64 = pkt.split(';').nth(2).unwrap();
            assert_eq!(b64.len() % 4, 0);
            decoded.extend_from_slice(&BASE64.decode(b64).unwrap());
        }
        assert_eq!(decoded, big.as_bytes());
    }

    #[test]
    fn osc_input_filter_strips_osc5522_and_osc52_across_chunks_preserving_keys() {
        let mut filter = OscInputFilter::new();
        let mut out = Vec::new();

        let stream = b"abc\x1b]5522;type=write:status=DONE\x1b\\\x1b[<0;10;5M\x1b]52;c;SGk=\x07xyz";
        for chunk in stream.chunks(3) {
            filter.feed(chunk, &mut out);
        }
        filter.flush_pending_prefix(&mut out);
        assert_eq!(out, b"abc\x1b[<0;10;5Mxyz");

        // Lone ESC flushes cleanly on timeout.
        out.clear();
        filter.feed(b"\x1b", &mut out);
        assert!(out.is_empty());
        assert!(filter.is_pending());
        filter.flush_pending_prefix(&mut out);
        assert_eq!(out, b"\x1b");
        assert!(!filter.is_pending());
    }
}
