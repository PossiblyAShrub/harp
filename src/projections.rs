use std::{
    hash::{Hash, Hasher},
    io::{self, Read, Write},
    path::Path,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

static WATCHERS: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

fn watchers() -> &'static (Mutex<u64>, Condvar) {
    WATCHERS.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

pub fn wake_watchers() {
    let (lock, cvar) = watchers();
    let mut seq = lock.lock().unwrap();
    *seq = seq.wrapping_add(1);
    cvar.notify_all();
}

pub fn watcher_seq() -> u64 {
    *watchers().0.lock().unwrap()
}

pub fn wait_watchers(last_seq: u64, timeout: Duration) -> u64 {
    let (lock, cvar) = watchers();
    let seq = lock.lock().unwrap();
    if *seq != last_seq {
        return *seq;
    }
    let (guard, _) = cvar.wait_timeout(seq, timeout).unwrap();
    *guard
}

use anyhow::Result;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    prelude::Buffer,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget},
};

use crate::{
    keybinds::{Binding, MANAGING_BINDS, build_which_key_lines},
    projection_scope::{self, ProjectionScope},
};
use tui_term::{
    vt100::{self, MouseProtocolEncoding, MouseProtocolMode},
    widget::PseudoTerminal,
};

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Mode {
    Interacting,
    Managing,
}

/// Maximum number of scrolled-off rows kept per terminal projection.
pub const SCROLLBACK_LINES: usize = 1000;

pub struct ProjectionStatus {
    mode: Mode,
    error: Option<String>,
    scope_name: Option<String>,
    chord_breadcrumbs: Vec<&'static str>,
    active_bindings: &'static [Binding],
}

impl ProjectionStatus {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            error: None,
            scope_name: None,
            chord_breadcrumbs: Vec::new(),
            active_bindings: MANAGING_BINDS,
        }
    }

    pub fn set_mode(&mut self, mode: Mode) {
        self.mode = mode;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    pub fn set_scope_name(&mut self, scope_name: Option<String>) {
        self.scope_name = scope_name;
    }

    pub fn set_chord(&mut self, breadcrumbs: Vec<&'static str>, bindings: &'static [Binding]) {
        self.chord_breadcrumbs = breadcrumbs;
        self.active_bindings = bindings;
    }

    /// Number of terminal rows needed to render the status / which-key bar at `width`.
    pub fn height(&self, width: u16) -> u16 {
        if self.error.is_some() || self.mode == Mode::Interacting {
            return 1;
        }
        let rows = build_which_key_lines(self.active_bindings, width).len();
        1 + rows.max(1) as u16
    }
}

impl Widget for &ProjectionStatus {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        Clear.render(area, buf);

        let scope_label = self.scope_name.as_deref().map(|name| format!(" {name} "));
        let right_width = scope_label
            .as_ref()
            .map_or(0, |s| s.chars().count().min(area.width as usize) as u16);

        let v_chunks = Layout::new(
            Direction::Vertical,
            [Constraint::Length(1), Constraint::Min(0)],
        )
        .split(area);

        let header_chunks = Layout::new(
            Direction::Horizontal,
            [Constraint::Min(0), Constraint::Length(right_width)],
        )
        .split(v_chunks[0]);

        if let Some(err) = &self.error {
            let line = Line::from(vec![
                Span::styled(
                    " ERROR ",
                    Style::default()
                        .fg(Color::White)
                        .bg(Color::Red)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {err}"), Style::default().fg(Color::Red)),
            ]);
            Paragraph::new(line).render(header_chunks[0], buf);
        } else {
            match self.mode {
                Mode::Interacting => {
                    let line = Line::from(vec![
                        Span::styled(
                            " INTERACTING ",
                            Style::default()
                                .fg(Color::Black)
                                .bg(Color::Green)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            " Ctrl+Space: manage | App keys pass through",
                            Style::default().fg(Color::Gray),
                        ),
                    ]);
                    Paragraph::new(line).render(header_chunks[0], buf);
                }
                Mode::Managing => {
                    let mut spans = vec![Span::styled(
                        " MANAGING ",
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    )];
                    if self.chord_breadcrumbs.is_empty() {
                        spans.push(Span::styled(
                            " drag border/tab · Shift+drop: tab",
                            Style::default().fg(Color::DarkGray),
                        ));
                    } else {
                        for crumb in &self.chord_breadcrumbs {
                            spans.push(Span::styled(" › ", Style::default().fg(Color::DarkGray)));
                            spans.push(Span::styled(
                                *crumb,
                                Style::default()
                                    .fg(Color::Cyan)
                                    .add_modifier(Modifier::BOLD),
                            ));
                        }
                        spans.push(Span::styled(
                            "  Esc: cancel · Backspace: back",
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    Paragraph::new(Line::from(spans)).render(header_chunks[0], buf);

                    if v_chunks[1].height > 0 {
                        let which_key_lines =
                            build_which_key_lines(self.active_bindings, area.width);
                        Paragraph::new(which_key_lines).render(v_chunks[1], buf);
                    }
                }
            }
        }

        if let Some(label) = scope_label {
            Paragraph::new(Span::styled(
                label,
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .render(header_chunks[1], buf);
        }
    }
}

pub trait ProjectionProgram: Sync {
    fn label(&self) -> &str;
    fn program(&self) -> &str;
    fn launch(&self, cols: u16, rows: u16, cwd: &Path) -> Result<ProjectionTerm>;
}

pub struct CommandProgram<'a> {
    pub label: &'a str,
    pub program: &'a str,
}

impl ProjectionProgram for CommandProgram<'_> {
    fn label(&self) -> &str {
        self.label
    }

    fn program(&self) -> &str {
        self.program
    }

    fn launch(&self, cols: u16, rows: u16, cwd: &Path) -> Result<ProjectionTerm> {
        ProjectionTerm::with_command(cols, rows, self.program, cwd)
    }
}

#[derive(Default)]
struct TitleCallbacks {
    window_title: Option<String>,
    icon_name: Option<String>,
}

impl TitleCallbacks {
    fn title(&self) -> Option<&str> {
        self.window_title.as_deref().or(self.icon_name.as_deref())
    }
}

impl vt100::Callbacks for TitleCallbacks {
    fn set_window_icon_name(&mut self, _: &mut vt100::Screen, icon_name: &[u8]) {
        let raw = String::from_utf8_lossy(icon_name);
        crate::debug::log_debug_event(format!("title received (OSC 1 icon): {raw:?}"));
        self.icon_name = sanitize_title(icon_name);
    }

    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        let raw = String::from_utf8_lossy(title);
        crate::debug::log_debug_event(format!("title received (OSC 0/2): {raw:?}"));
        self.window_title = sanitize_title(title);
    }
}

fn sanitize_title(bytes: &[u8]) -> Option<String> {
    let cleaned: String = String::from_utf8_lossy(bytes)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Feeds terminal output into `parser`, catching any panic inside `vt100`
/// so a single malformed sequence cannot poison the mutex and crash the server.
fn process_parser_bytes(parser: &Mutex<vt100::Parser<TitleCallbacks>>, bytes: &[u8]) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .process(bytes);
    }));
    if result.is_err() {
        crate::debug::log_crash_event(
            "server",
            "recovered from vt100::Parser::process panic on PTY output",
        );
    }
}

pub(crate) fn projection_command(program: &str, cwd: &Path) -> CommandBuilder {
    let mut cmd = CommandBuilder::new(program);
    cmd.cwd(cwd);
    // Apps run inside Harp's vt100 emulator. Advertise a compatible terminal
    // so they do not emit extensions intended for the host terminal.
    cmd.env("TERM", "xterm-256color");
    cmd
}

pub struct ProjectionTerm {
    master: Option<Box<dyn MasterPty + Send>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    systemd_scope: Option<Arc<ProjectionScope>>,
    closed: Arc<AtomicBool>,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    parser: Arc<Mutex<vt100::Parser<TitleCallbacks>>>,
    exited: Arc<AtomicBool>,
    revision: Arc<AtomicU64>,
    size: (u16, u16),
    program: String,
    /// Character cell size in pixels, as reported by the real terminal. Used
    /// for the PTY's TIOCGWINSZ pixel size and to answer size queries.
    cell_px: Arc<Mutex<(u16, u16)>>,
    /// Whether the attached client terminal supports Kitty's `OSC 5522`
    /// clipboard protocol.
    kitty_clipboard: Arc<AtomicBool>,
    /// Escape sequences waiting to be forwarded to the real terminal.
    passthrough: Arc<Mutex<Vec<u8>>>,
    /// Hash of the scrollback serialization from the last snapshot, used to
    /// avoid re-sending unchanged history on every poll.
    last_scrollback_hash: AtomicU64,
}

impl Drop for ProjectionTerm {
    fn drop(&mut self) {
        // Signal any in-process builtin and drop the writer to send EOF,
        // letting the reader thread's blocking read return.
        self.closed.store(true, Ordering::Release);
        if let Some(scope) = &self.systemd_scope {
            scope.stop();
        }
        *self.writer.lock().unwrap() = None;
        wake_watchers();
    }
}

impl ProjectionTerm {
    pub fn new() -> Result<Self> {
        Self::with_size(80, 24)
    }

    pub fn with_size(cols: u16, rows: u16) -> Result<Self> {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new("/").to_path_buf());
        Self::with_command(cols, rows, "zsh", &cwd)
    }

    pub fn with_command(cols: u16, rows: u16, program: &str, cwd: &Path) -> Result<Self> {
        let cols = cols.max(1);
        let rows = rows.max(1);

        let size = PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        };
        let (pty, mut child, scope) = match projection_scope::launch(size, program, cwd)? {
            Some(scoped) => (scoped.pty, scoped.child, Some(scoped.scope)),
            None => {
                let pty = native_pty_system().openpty(size)?;
                let child = pty.slave.spawn_command(projection_command(program, cwd))?;
                (pty, child, None)
            }
        };
        crate::debug::log_debug_event(format!("started projection: {program}"));
        let io = pty.master.try_clone_reader().and_then(|reader| {
            let writer = pty.master.take_writer()?;
            Ok((reader, writer))
        });
        let (reader, writer) = match io {
            Ok(io) => io,
            Err(err) => {
                if let Some(scope) = &scope {
                    scope.stop();
                }
                let _ = child.kill();
                let _ = child.wait();
                return Err(err);
            }
        };
        let killer = scope.is_none().then(|| child.clone_killer());
        let on_eof: Box<dyn FnOnce() + Send> = if let Some(scope) = &scope {
            let scope = Arc::clone(scope);
            // Descendants can keep the PTY open after the child exits. Stop
            // the scope as soon as its main process exits to close the PTY.
            let waiter = thread::spawn(move || {
                let _ = child.wait();
                scope.stop();
            });
            Box::new(move || {
                let _ = waiter.join();
            })
        } else {
            Box::new(move || {
                let _ = child.wait();
            })
        };

        Self::from_io(
            reader,
            writer,
            Some(pty.master),
            killer,
            scope,
            cols,
            rows,
            program,
            on_eof,
        )
    }

    /// Creates an in-process projection connected to the other end of a
    /// bidirectional stream instead of spawning an external child process.
    pub fn with_builtin(
        cols: u16,
        rows: u16,
        name: &str,
        run: impl FnOnce(std::os::unix::net::UnixStream, &AtomicBool) + Send + 'static,
    ) -> Result<Self> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let (term_side, builtin_side) = std::os::unix::net::UnixStream::pair()?;
        let reader = Box::new(term_side.try_clone()?);
        let writer = Box::new(term_side);
        let term = Self::from_io(reader, writer, None, None, None, cols, rows, name, || {})?;
        let closed = Arc::clone(&term.closed);
        thread::spawn(move || {
            run(builtin_side, &closed);
        });
        Ok(term)
    }

    #[allow(clippy::too_many_arguments)]
    fn from_io(
        mut reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        master: Option<Box<dyn MasterPty + Send>>,
        killer: Option<Box<dyn ChildKiller + Send + Sync>>,
        systemd_scope: Option<Arc<ProjectionScope>>,
        cols: u16,
        rows: u16,
        program: &str,
        on_eof: impl FnOnce() + Send + 'static,
    ) -> Result<Self> {
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            rows,
            cols,
            SCROLLBACK_LINES,
            TitleCallbacks::default(),
        )));
        let exited = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let revision = Arc::new(AtomicU64::new(1));

        let writer = Arc::new(Mutex::new(Some(writer)));
        let cell_px = Arc::new(Mutex::new((0u16, 0u16)));
        let kitty_clipboard = Arc::new(AtomicBool::new(false));
        let passthrough = Arc::new(Mutex::new(Vec::new()));
        let parser_clone = Arc::clone(&parser);
        let exited_clone = Arc::clone(&exited);
        let revision_clone = Arc::clone(&revision);
        let writer_clone = Arc::clone(&writer);
        let cell_px_clone = Arc::clone(&cell_px);
        let kitty_clipboard_clone = Arc::clone(&kitty_clipboard);
        let passthrough_clone = Arc::clone(&passthrough);

        thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            let mut filter = PassthroughFilter::new();
            let mut sync_buf = Vec::new();
            const MAX_SYNC_BUF: usize = 1024 * 1024;

            while let Ok(n) = reader.read(&mut buffer) {
                if n == 0 {
                    break;
                }

                let mut screen = Vec::new();
                let mut passthrough = Vec::new();
                let mut responses = Vec::new();
                let cell_px = *cell_px_clone.lock().unwrap();
                let kitty_clipboard = kitty_clipboard_clone.load(Ordering::Acquire);
                let (size, cursor) = {
                    let parser = parser_clone.lock().unwrap();
                    (parser.screen().size(), parser.screen().cursor_position())
                };
                filter.feed(
                    &buffer[..n],
                    &mut screen,
                    &mut passthrough,
                    &mut responses,
                    cell_px,
                    kitty_clipboard,
                    size,
                    cursor,
                );

                if !responses.is_empty()
                    && let Some(writer) = writer_clone.lock().unwrap().as_mut()
                {
                    let _ = writer.write_all(&responses);
                    let _ = writer.flush();
                }
                if !passthrough.is_empty() {
                    const MAX_PASSTHROUGH_BUF: usize = 16 * 1024 * 1024;
                    let mut guard = passthrough_clone.lock().unwrap();
                    if guard.len() + passthrough.len() <= MAX_PASSTHROUGH_BUF {
                        guard.extend_from_slice(&passthrough);
                    }
                }

                if filter.in_sync_update() && sync_buf.len() + screen.len() <= MAX_SYNC_BUF {
                    sync_buf.extend_from_slice(&screen);
                    continue;
                }

                if !sync_buf.is_empty() {
                    sync_buf.extend_from_slice(&screen);
                    process_parser_bytes(&parser_clone, &sync_buf);
                    sync_buf.clear();
                } else if !screen.is_empty() {
                    process_parser_bytes(&parser_clone, &screen);
                }
                revision_clone.fetch_add(1, Ordering::Release);
                wake_watchers();
            }

            if !sync_buf.is_empty() {
                process_parser_bytes(&parser_clone, &sync_buf);
                revision_clone.fetch_add(1, Ordering::Release);
                wake_watchers();
            }

            on_eof();
            exited_clone.store(true, Ordering::Release);
            revision_clone.fetch_add(1, Ordering::Release);
            wake_watchers();
        });

        Ok(Self {
            master,
            killer,
            systemd_scope,
            closed,
            writer,
            parser,
            exited,
            revision,
            size: (cols, rows),
            program: program.to_string(),
            cell_px,
            kitty_clipboard,
            passthrough,
            last_scrollback_hash: AtomicU64::new(u64::MAX),
        })
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    pub fn title(&self) -> String {
        if let Some(title) = self.parser.lock().unwrap().callbacks().title() {
            return title.to_string();
        }
        Path::new(&self.program)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| self.program.clone())
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn state_snapshot(&self) -> (u16, u16, Vec<u8>, Vec<u8>, bool, bool) {
        let mut parser = self.parser.lock().unwrap();
        let (rows, cols) = parser.screen().size();
        let state = parser.screen().state_formatted();

        // Scrollback only exists for the main screen; while an application is
        // on the alternate screen (vim, less, ...) there is nothing to scroll
        // and the history must not be repainted underneath it.
        let scrollback = if parser.screen().alternate_screen() {
            Vec::new()
        } else {
            let history = serialize_history(&mut parser);
            let hash = hash_bytes(&history);
            if hash == self.last_scrollback_hash.load(Ordering::Acquire) {
                Vec::new()
            } else {
                self.last_scrollback_hash.store(hash, Ordering::Release);
                pad_scrollback(history, rows)
            }
        };

        let alternate_screen = parser.screen().alternate_screen();
        let mouse_capture = parser.screen().mouse_protocol_mode() != MouseProtocolMode::None;
        (
            cols,
            rows,
            state,
            scrollback,
            alternate_screen,
            mouse_capture,
        )
    }

    pub fn handle_event(&mut self, event: &Event) -> io::Result<()> {
        match event {
            Event::Key(key_event) => self.handle_key_event(*key_event),
            Event::Mouse(mouse_event) => self.handle_mouse_event(*mouse_event),
            Event::Paste(text) => self.handle_paste(text),
            Event::Resize(cols, rows) => self.resize(*cols, *rows),
            Event::FocusGained | Event::FocusLost => Ok(()),
        }
    }

    pub fn force_close(&mut self) {
        self.closed.store(true, Ordering::Release);
        if let Some(killer) = &mut self.killer {
            let _ = killer.kill();
        }
        if let Some(scope) = &self.systemd_scope {
            scope.stop();
        }
        *self.writer.lock().unwrap() = None;
        wake_watchers();
    }

    pub fn handle_key_event(&mut self, key_event: KeyEvent) -> io::Result<()> {
        let application_cursor = self.parser.lock().unwrap().screen().application_cursor();
        if let Some(bytes) = encode_key_event(key_event, application_cursor)
            && let Some(writer) = self.writer.lock().unwrap().as_mut()
        {
            writer.write_all(&bytes)?;
            writer.flush()?;
        }

        Ok(())
    }

    pub fn handle_mouse_event(&mut self, mouse_event: MouseEvent) -> io::Result<()> {
        let (mode, encoding) = {
            let parser = self.parser.lock().unwrap();
            let screen = parser.screen();
            (
                screen.mouse_protocol_mode(),
                screen.mouse_protocol_encoding(),
            )
        };

        if let Some(bytes) = encode_mouse_event(mouse_event, mode, encoding)
            && let Some(writer) = self.writer.lock().unwrap().as_mut()
        {
            writer.write_all(&bytes)?;
            writer.flush()?;
        }

        Ok(())
    }

    pub fn handle_paste(&mut self, text: &str) -> io::Result<()> {
        let bracketed = self.parser.lock().unwrap().screen().bracketed_paste();
        let mut guard = self.writer.lock().unwrap();
        let Some(writer) = guard.as_mut() else {
            return Ok(());
        };
        if bracketed {
            writer.write_all(b"\x1b[200~")?;
            let sanitized = text.replace("\x1b[201~", "");
            writer.write_all(sanitized.as_bytes())?;
            writer.write_all(b"\x1b[201~")?;
        } else {
            writer.write_all(text.replace('\n', "\r").as_bytes())?;
        }
        writer.flush()
    }

    /// Sets the character cell size in pixels and applies it to the PTY so the
    /// child sees it through TIOCGWINSZ and size queries.
    pub fn set_cell_size(&mut self, cell_w: u16, cell_h: u16) -> io::Result<()> {
        *self.cell_px.lock().unwrap() = (cell_w, cell_h);
        self.apply_pixel_size()
    }

    /// Updates whether the client's terminal supports Kitty's `OSC 5522`
    /// clipboard protocol.
    pub fn set_kitty_clipboard(&mut self, supported: bool) {
        self.kitty_clipboard.store(supported, Ordering::Release);
    }

    fn apply_pixel_size(&mut self) -> io::Result<()> {
        let Some(master) = &self.master else {
            return Ok(());
        };
        let (cols, rows) = self.size;
        let (cell_w, cell_h) = *self.cell_px.lock().unwrap();
        master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: cell_w.saturating_mul(cols),
                pixel_height: cell_h.saturating_mul(rows),
            })
            .map_err(io::Error::other)
    }

    /// Drains the escape sequences queued up to be forwarded to the real
    /// terminal (kitty graphics protocol and friends).
    pub fn take_passthrough(&mut self) -> Vec<u8> {
        std::mem::take(&mut *self.passthrough.lock().unwrap())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        let cols = cols.max(1);
        let rows = rows.max(1);

        if self.size == (cols, rows) {
            return Ok(());
        }

        self.parser
            .lock()
            .unwrap()
            .screen_mut()
            .set_size(rows, cols);
        if let Some(master) = &self.master {
            let (cell_w, cell_h) = *self.cell_px.lock().unwrap();
            master
                .resize(PtySize {
                    rows,
                    cols,
                    pixel_width: cell_w.saturating_mul(cols),
                    pixel_height: cell_h.saturating_mul(rows),
                })
                .map_err(io::Error::other)?;
        }
        self.size = (cols, rows);
        self.revision.fetch_add(1, Ordering::Release);

        Ok(())
    }
}

/// Splits a pane's output stream into bytes for the terminal screen, bytes to
/// pass through to the real terminal (kitty graphics protocol APC codes) and
/// answers to terminal size queries.
///
/// The stream is scanned one byte at a time and can span multiple `feed`
/// calls, so the state carries over between reads.
struct PassthroughFilter {
    state: FilterState,
    in_sync_update: bool,
    last_char: Option<[u8; 4]>,
    last_char_len: u8,
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_expected: u8,
    /// Tracked 0-based cursor column (`col == cols` represents pending wrap at
    /// the right margin). Used to clear `vt100`'s pending wrap before cursor
    /// moves (`CUU`/`CUD`/`CUB`/`VPA`/`BS`) that `vt100` otherwise leaves at
    /// `pos.col == cols`.
    col: u16,
    saved_col: u16,
    last_cols: u16,
    /// Accumulates decoded `text/*` bytes for an in-flight `OSC 5522` write
    /// when the host terminal only supports `OSC 52` fallback.
    osc5522_fallback_buf: Option<Vec<u8>>,
}

enum FilterState {
    Normal,
    Esc,
    /// Inside a CSI sequence; collects parameter bytes until the final byte.
    Csi {
        params: Vec<u8>,
    },
    /// Inside an APC sequence (graphics transmission), collected for
    /// forwarding.
    Apc {
        buf: Vec<u8>,
        saw_esc: bool,
    },
    /// Collecting the numeric OSC header (up to the first `;`) so clipboard
    /// commands (`52;`, `5522;`) can be routed without a 64-byte size cap.
    OscHeader {
        buf: Vec<u8>,
        saw_esc: bool,
    },
    /// Inside an `OSC 52` sequence; collected in full until `BEL` or `ST` so
    /// multi-read clipboard writes are emitted atomically to `passthrough`
    /// without interleaving mid-sequence with `ratatui` frame draws.
    Osc52 {
        buf: Vec<u8>,
        saw_esc: bool,
    },
    /// Inside a Kitty `OSC 5522` clipboard packet (body after `5522;`).
    Osc5522 {
        buf: Vec<u8>,
        saw_esc: bool,
    },
    /// Inside any other OSC sequence (`0;`, `2;`, `10;?`, ...); short sequences
    /// are buffered to inspect queries, long ones stream straight through to
    /// the screen parser.
    OscOther {
        buf: Vec<u8>,
        streaming: bool,
        saw_esc: bool,
    },
}

impl PassthroughFilter {
    fn new() -> Self {
        Self {
            state: FilterState::Normal,
            in_sync_update: false,
            last_char: None,
            last_char_len: 0,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_expected: 0,
            col: 0,
            saved_col: 0,
            last_cols: 0,
            osc5522_fallback_buf: None,
        }
    }

    fn in_sync_update(&self) -> bool {
        self.in_sync_update
    }

    /// Advances the tracked column after printing a glyph of `width` cells.
    /// When already at `cols` (pending wrap), the glyph wraps to column 0 of
    /// the next row first, landing at `width`.
    fn advance_col(&mut self, width: u16, cols: u16) {
        if cols == 0 || width == 0 {
            return;
        }
        if self.col >= cols {
            self.col = width.min(cols);
        } else {
            self.col = self.col.saturating_add(width).min(cols);
        }
    }

    /// `vt100` encodes pending wrap as `pos.col == cols` and does not clear it
    /// on `CUU`/`CUD`/`CUB`/`VPA`/`BS`, causing `CUB`/`BS` to be off by 1 and
    /// subsequent text after `CUU`/`CUD`/`VPA` to wrap onto the wrong row.
    /// Emitting `CHA cols` (`CSI cols G`) clamps `pos.col` back to `cols - 1`
    /// without changing the row.
    fn clear_pending_wrap(&mut self, cols: u16, screen: &mut Vec<u8>) {
        if cols > 0 && self.col >= cols {
            screen.extend_from_slice(format!("\x1b[{cols}G").as_bytes());
            self.col = cols - 1;
        }
    }

    /// Mirrors CSI horizontal cursor effects so `self.col` stays aligned with
    /// `vt100` across mid-chunk movements, tabs, REP, and alt-screen switches.
    fn update_col_for_csi(&mut self, params: &[u8], final_byte: u8, cols: u16) {
        if cols == 0 {
            return;
        }
        let max_col = cols.saturating_sub(1);
        match final_byte {
            b'G' | b'`' => {
                let c = parse_csi_u16(params).unwrap_or(1).max(1);
                self.col = c.saturating_sub(1).min(max_col);
            }
            b'H' | b'f' => {
                let c = params
                    .split(|&b| b == b';')
                    .nth(1)
                    .and_then(parse_csi_u16)
                    .unwrap_or(1)
                    .max(1);
                self.col = c.saturating_sub(1).min(max_col);
            }
            b'C' => {
                let n = parse_csi_u16(params).unwrap_or(1).max(1);
                self.col = self.col.saturating_add(n).min(max_col);
            }
            b'D' => {
                let n = parse_csi_u16(params).unwrap_or(1).max(1);
                self.col = self.col.saturating_sub(n);
            }
            b'E' | b'F' => self.col = 0,
            b'I' => {
                let count = parse_csi_u16(params).unwrap_or(1).clamp(1, 256);
                for _ in 0..count {
                    self.col = ((self.col / 8) + 1).saturating_mul(8).min(max_col);
                }
            }
            b'Z' => {
                self.col = cbt_target_col(self.col, params, cols);
            }
            b'b' if self.last_char.is_some() => {
                let cap = usize::from(cols).clamp(256, 4096);
                let count = (parse_csi_u16(params).unwrap_or(1).max(1) as usize).min(cap);
                for _ in 0..count {
                    self.advance_col(1, cols);
                }
            }
            b'h' if params == b"?1049" => {
                self.saved_col = self.col;
                self.col = 0;
            }
            b'l' if params == b"?1049" => {
                self.col = self.saved_col.min(cols);
            }
            _ => {}
        }
    }

    fn record_normal_byte(&mut self, b: u8, cols: u16) {
        if b < 0x20 || b == 0x7f {
            self.utf8_len = 0;
            self.utf8_expected = 0;
            match b {
                b'\r' => self.col = 0,
                b'\t' if cols > 0 => {
                    self.col = ((self.col / 8) + 1)
                        .saturating_mul(8)
                        .min(cols.saturating_sub(1));
                }
                0x08 => self.col = self.col.saturating_sub(1),
                _ => {}
            }
            return;
        }
        if b < 0x80 {
            self.last_char = Some([b, 0, 0, 0]);
            self.last_char_len = 1;
            self.utf8_len = 0;
            self.utf8_expected = 0;
            self.advance_col(1, cols);
            return;
        }
        if b >= 0xc2 {
            self.utf8_buf[0] = b;
            self.utf8_len = 1;
            self.utf8_expected = if b < 0xe0 {
                2
            } else if b < 0xf0 {
                3
            } else {
                4
            };
        } else if (0x80..=0xbf).contains(&b) && self.utf8_len > 0 {
            let idx = usize::from(self.utf8_len);
            if idx < 4 {
                self.utf8_buf[idx] = b;
                self.utf8_len += 1;
                if self.utf8_len == self.utf8_expected {
                    self.last_char = Some(self.utf8_buf);
                    self.last_char_len = self.utf8_len;
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.advance_col(1, cols);
                }
            }
        } else {
            self.utf8_len = 0;
            self.utf8_expected = 0;
        }
    }

    /// Processes one chunk of pty output. `screen` gets the bytes that should
    /// go into the vt100 parser, `passthrough` the bytes to forward to the
    /// real terminal, and `responses` the bytes to write back into the pty.
    #[allow(clippy::too_many_arguments)]
    fn feed(
        &mut self,
        bytes: &[u8],
        screen: &mut Vec<u8>,
        passthrough: &mut Vec<u8>,
        responses: &mut Vec<u8>,
        cell_px: (u16, u16),
        kitty_clipboard: bool,
        size: (u16, u16),
        cursor: (u16, u16),
    ) {
        if size.1 != self.last_cols {
            self.last_cols = size.1;
            self.col = self.col.min(size.1);
        }
        for &b in bytes {
            self.feed_byte(
                b,
                screen,
                passthrough,
                responses,
                cell_px,
                kitty_clipboard,
                size,
                cursor,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn feed_byte(
        &mut self,
        b: u8,
        screen: &mut Vec<u8>,
        passthrough: &mut Vec<u8>,
        responses: &mut Vec<u8>,
        cell_px: (u16, u16),
        kitty_clipboard: bool,
        size: (u16, u16),
        cursor: (u16, u16),
    ) {
        match std::mem::replace(&mut self.state, FilterState::Normal) {
            FilterState::Normal => {
                if b == 0x1b {
                    self.utf8_len = 0;
                    self.utf8_expected = 0;
                    self.state = FilterState::Esc;
                } else {
                    if b == 0x08 {
                        self.clear_pending_wrap(size.1, screen);
                    }
                    self.record_normal_byte(b, size.1);
                    screen.push(b);
                    self.state = FilterState::Normal;
                }
            }
            FilterState::Esc => match b {
                b'[' => {
                    self.state = FilterState::Csi { params: Vec::new() };
                }
                b'_' => {
                    self.state = FilterState::Apc {
                        buf: vec![0x1b, b'_'],
                        saw_esc: false,
                    };
                }
                b']' => {
                    self.state = FilterState::OscHeader {
                        buf: Vec::with_capacity(8),
                        saw_esc: false,
                    };
                }
                _ => {
                    screen.push(0x1b);
                    screen.push(b);
                    self.state = FilterState::Normal;
                }
            },
            FilterState::Csi { mut params } => {
                if (0x40..=0x7e).contains(&b) {
                    // Final byte.
                    if params == b"?2026" && (b == b'h' || b == b'l') {
                        self.in_sync_update = b == b'h';
                    } else if let Some(response) = device_query_response(
                        &params,
                        b,
                        cell_px,
                        kitty_clipboard,
                        size,
                        cursor,
                        self.in_sync_update,
                    ) {
                        responses.extend_from_slice(&response);
                    } else {
                        let cols = size.1;
                        // Cursor-movement sequences clear pending wrap in
                        // standard terminals, whereas `vt100` leaves
                        // `pos.col == cols`. Erase sequences (`ED`/`EL`/`ECH`)
                        // are intentionally excluded because they do not clear
                        // pending wrap in standard terminals.
                        let clears_pending_wrap = matches!(b, b'A' | b'B' | b'D' | b'd');
                        if clears_pending_wrap {
                            self.clear_pending_wrap(cols, screen);
                        }
                        let prev_col = self.col;
                        self.update_col_for_csi(&params, b, cols);
                        emit_translated_csi(
                            &params,
                            b,
                            size,
                            prev_col,
                            self.last_char
                                .as_ref()
                                .map(|c| &c[..usize::from(self.last_char_len)]),
                            screen,
                        );
                    }
                    self.state = FilterState::Normal;
                } else {
                    params.push(b);
                    self.state = FilterState::Csi { params };
                }
            }
            FilterState::Apc { mut buf, saw_esc } => {
                buf.push(b);
                match (saw_esc, b) {
                    (true, b'\\') | (false, 0x07) => {
                        // Graphics capability queries are answered here so the
                        // child doesn't wait forever for a reply that would
                        // land on the client's stdin.
                        if let Some(response) = answer_graphics_query(&buf) {
                            responses.extend_from_slice(&response);
                        } else {
                            passthrough.extend_from_slice(&buf);
                        }
                        self.state = FilterState::Normal;
                    }
                    (_, 0x1b) => {
                        self.state = FilterState::Apc { buf, saw_esc: true };
                    }
                    _ => {
                        self.state = FilterState::Apc {
                            buf,
                            saw_esc: false,
                        };
                    }
                }
            }
            FilterState::OscHeader { mut buf, saw_esc } => match (saw_esc, b) {
                (true, b'\\') => {
                    let body = buf.strip_suffix(b"\x1b").unwrap_or(&buf);
                    screen.extend_from_slice(b"\x1b]");
                    screen.extend_from_slice(body);
                    screen.extend_from_slice(b"\x1b\\");
                    self.state = FilterState::Normal;
                }
                (false, 0x07) => {
                    screen.extend_from_slice(b"\x1b]");
                    screen.extend_from_slice(&buf);
                    screen.push(0x07);
                    self.state = FilterState::Normal;
                }
                _ => {
                    buf.push(b);
                    let next_saw_esc = !saw_esc && b == 0x1b;
                    if b == b';' {
                        if buf == b"52;" {
                            self.state = FilterState::Osc52 {
                                buf,
                                saw_esc: false,
                            };
                        } else if buf == b"5522;" {
                            self.state = FilterState::Osc5522 {
                                buf: Vec::new(),
                                saw_esc: false,
                            };
                        } else {
                            self.state = FilterState::OscOther {
                                buf,
                                streaming: false,
                                saw_esc: false,
                            };
                        }
                    } else if buf.len() > 16 {
                        screen.extend_from_slice(b"\x1b]");
                        screen.extend_from_slice(&buf);
                        buf.clear();
                        self.state = FilterState::OscOther {
                            buf,
                            streaming: true,
                            saw_esc: next_saw_esc,
                        };
                    } else {
                        self.state = FilterState::OscHeader {
                            buf,
                            saw_esc: next_saw_esc,
                        };
                    }
                }
            },
            FilterState::Osc52 { mut buf, saw_esc } => {
                const MAX_OSC52_LEN: usize = 64 * 1024 * 1024;
                match (saw_esc, b) {
                    (true, b'\\') => {
                        let body = buf.strip_suffix(b"\x1b").unwrap_or(&buf);
                        if !is_osc52_read_query(body) {
                            passthrough.extend_from_slice(b"\x1b]");
                            passthrough.extend_from_slice(body);
                            passthrough.extend_from_slice(b"\x1b\\");
                        }
                        self.state = FilterState::Normal;
                    }
                    (false, 0x07) => {
                        if !is_osc52_read_query(&buf) {
                            passthrough.extend_from_slice(b"\x1b]");
                            passthrough.extend_from_slice(&buf);
                            passthrough.push(0x07);
                        }
                        self.state = FilterState::Normal;
                    }
                    _ => {
                        if buf.len() < MAX_OSC52_LEN {
                            buf.push(b);
                        }
                        let next_saw_esc = !saw_esc && b == 0x1b;
                        self.state = FilterState::Osc52 {
                            buf,
                            saw_esc: next_saw_esc,
                        };
                    }
                }
            }
            FilterState::Osc5522 { mut buf, saw_esc } => {
                const MAX_OSC5522_PACKET: usize = 8 * 1024 * 1024;
                match (saw_esc, b) {
                    (true, b'\\') => {
                        let body = buf.strip_suffix(b"\x1b").unwrap_or(&buf);
                        handle_osc5522_packet(
                            body,
                            kitty_clipboard,
                            &mut self.osc5522_fallback_buf,
                            passthrough,
                            responses,
                        );
                        self.state = FilterState::Normal;
                    }
                    (false, 0x07) => {
                        handle_osc5522_packet(
                            &buf,
                            kitty_clipboard,
                            &mut self.osc5522_fallback_buf,
                            passthrough,
                            responses,
                        );
                        self.state = FilterState::Normal;
                    }
                    _ => {
                        if buf.len() < MAX_OSC5522_PACKET {
                            buf.push(b);
                        }
                        let next_saw_esc = !saw_esc && b == 0x1b;
                        self.state = FilterState::Osc5522 {
                            buf,
                            saw_esc: next_saw_esc,
                        };
                    }
                }
            }
            FilterState::OscOther {
                mut buf,
                mut streaming,
                saw_esc,
            } => {
                const MAX_OSC_QUERY_LEN: usize = 64;
                if streaming {
                    screen.push(b);
                    match (saw_esc, b) {
                        (true, b'\\') | (false, 0x07) => {
                            self.state = FilterState::Normal;
                        }
                        (false, 0x1b) => {
                            self.state = FilterState::OscOther {
                                buf,
                                streaming: true,
                                saw_esc: true,
                            };
                        }
                        _ => {
                            self.state = FilterState::OscOther {
                                buf,
                                streaming: true,
                                saw_esc: false,
                            };
                        }
                    }
                } else {
                    match (saw_esc, b) {
                        (true, b'\\') => {
                            // `buf` ends with the 0x1b of ST; strip it before matching.
                            let body = buf.strip_suffix(b"\x1b").unwrap_or(&buf);
                            if let Some(resp) = osc_query_response(body, b"\x1b\\") {
                                responses.extend_from_slice(&resp);
                            } else {
                                screen.extend_from_slice(b"\x1b]");
                                screen.extend_from_slice(body);
                                screen.extend_from_slice(b"\x1b\\");
                            }
                            self.state = FilterState::Normal;
                        }
                        (false, 0x07) => {
                            if let Some(resp) = osc_query_response(&buf, b"\x07") {
                                responses.extend_from_slice(&resp);
                            } else {
                                screen.extend_from_slice(b"\x1b]");
                                screen.extend_from_slice(&buf);
                                screen.push(0x07);
                            }
                            self.state = FilterState::Normal;
                        }
                        _ => {
                            buf.push(b);
                            let next_saw_esc = !saw_esc && b == 0x1b;
                            if buf.len() > MAX_OSC_QUERY_LEN {
                                screen.extend_from_slice(b"\x1b]");
                                screen.extend_from_slice(&buf);
                                buf.clear();
                                streaming = true;
                            }
                            self.state = FilterState::OscOther {
                                buf,
                                streaming,
                                saw_esc: next_saw_esc,
                            };
                        }
                    }
                }
            }
        }
    }
}

/// True when `body` (starting with `52;`) is an `OSC 52` clipboard read query
/// (`52;<where>;?`).
fn is_osc52_read_query(body: &[u8]) -> bool {
    let Some(rest) = body.strip_prefix(b"52;") else {
        return false;
    };
    let Some(semi) = rest.iter().position(|&b| b == b';') else {
        return false;
    };
    &rest[semi + 1..] == b"?"
}

/// Processes a single Kitty `OSC 5522` packet (`body` after `5522;`):
/// - When `kitty_clipboard` is enabled, forwards write/wdata/walias packets
///   directly to the host terminal and answers the final `type=wdata` commit
///   with `status=DONE` on the child PTY so tools like `kitten clipboard`
///   complete without blocking.
/// - When `kitty_clipboard` is disabled, translates `text/*` `OSC 5522` writes
///   into a standard `OSC 52` write and still acknowledges `status=DONE`.
fn handle_osc5522_packet(
    body: &[u8],
    kitty_clipboard: bool,
    fallback_buf: &mut Option<Vec<u8>>,
    passthrough: &mut Vec<u8>,
    responses: &mut Vec<u8>,
) {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

    let (meta_bytes, payload_bytes) = match body.iter().position(|&b| b == b';') {
        Some(idx) => (&body[..idx], &body[idx + 1..]),
        None => (body, &[][..]),
    };

    let mut typ: Option<&[u8]> = None;
    let mut mime_b64: Option<&[u8]> = None;
    let mut id_raw: Option<&[u8]> = None;

    for pair in meta_bytes.split(|&b| b == b':') {
        if let Some(eq) = pair.iter().position(|&b| b == b'=') {
            match &pair[..eq] {
                b"type" => typ = Some(&pair[eq + 1..]),
                b"mime" => mime_b64 = Some(&pair[eq + 1..]),
                b"id" => id_raw = Some(&pair[eq + 1..]),
                _ => {}
            }
        }
    }

    let id_suffix = sanitize_osc5522_id(id_raw);

    match typ {
        Some(b"write") => {
            *fallback_buf = Some(Vec::new());
            if kitty_clipboard {
                passthrough.extend_from_slice(b"\x1b]5522;");
                passthrough.extend_from_slice(body);
                passthrough.extend_from_slice(b"\x1b\\");
            }
        }
        Some(b"walias") => {
            if kitty_clipboard {
                passthrough.extend_from_slice(b"\x1b]5522;");
                passthrough.extend_from_slice(body);
                passthrough.extend_from_slice(b"\x1b\\");
            }
        }
        Some(b"wdata") => {
            let has_mime = mime_b64.is_some_and(|m| !m.is_empty());
            if has_mime {
                if kitty_clipboard {
                    passthrough.extend_from_slice(b"\x1b]5522;");
                    passthrough.extend_from_slice(body);
                    passthrough.extend_from_slice(b"\x1b\\");
                } else if let Some(buf) = fallback_buf.as_mut()
                    && let Some(m_b64) = mime_b64
                    && let Ok(mime_bytes) = BASE64.decode(m_b64)
                    && (mime_bytes == b"text/plain" || mime_bytes.starts_with(b"text/"))
                    && let Ok(decoded) = BASE64.decode(payload_bytes)
                {
                    buf.extend_from_slice(&decoded);
                }
            } else {
                // Empty `mime` marks the end-of-transmission commit packet.
                if kitty_clipboard {
                    passthrough.extend_from_slice(b"\x1b]5522;");
                    passthrough.extend_from_slice(body);
                    passthrough.extend_from_slice(b"\x1b\\");
                } else if let Some(bytes) = fallback_buf.take() {
                    passthrough.extend_from_slice(&crate::clipboard::encode_osc52_write(&bytes));
                }
                responses.extend_from_slice(b"\x1b]5522;type=write:status=DONE");
                responses.extend_from_slice(&id_suffix);
                responses.extend_from_slice(b"\x1b\\");
            }
        }
        Some(b"read") => {
            responses.extend_from_slice(b"\x1b]5522;type=read:status=EPERM");
            responses.extend_from_slice(&id_suffix);
            responses.extend_from_slice(b"\x1b\\");
        }
        _ => {}
    }
}

fn sanitize_osc5522_id(id: Option<&[u8]>) -> Vec<u8> {
    let Some(raw) = id else {
        return Vec::new();
    };
    let clean: Vec<u8> = raw
        .iter()
        .copied()
        .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'.'))
        .collect();
    if clean.is_empty() {
        Vec::new()
    } else {
        let mut out = Vec::with_capacity(4 + clean.len());
        out.extend_from_slice(b":id=");
        out.extend_from_slice(&clean);
        out
    }
}

/// Translates CSI sequences that `vt100` does not implement (HPA, HVP, REP,
/// CHT, CBT, and colon-separated or extended SGR parameters) into equivalent
/// sequences `vt100` understands so modern TUIs render accurately.
fn emit_translated_csi(
    params: &[u8],
    final_byte: u8,
    size: (u16, u16),
    prev_col: u16,
    last_char: Option<&[u8]>,
    screen: &mut Vec<u8>,
) {
    match final_byte {
        // HPA (`CSI n \``) -> CHA (`CSI n G`).
        b'`' => {
            screen.extend_from_slice(b"\x1b[");
            screen.extend_from_slice(params);
            screen.push(b'G');
        }
        // HVP (`CSI r;c f`) -> CUP (`CSI r;c H`).
        b'f' => {
            screen.extend_from_slice(b"\x1b[");
            screen.extend_from_slice(params);
            screen.push(b'H');
        }
        // REP (`CSI n b`): repeat the previous printed character `n` times.
        b'b' => {
            if let Some(ch) = last_char {
                let cap = usize::from(size.1).clamp(256, 4096);
                let count = parse_csi_u16(params).unwrap_or(1).max(1) as usize;
                for _ in 0..count.min(cap) {
                    screen.extend_from_slice(ch);
                }
            }
        }
        // CHT (`CSI n I`): cursor horizontal forward tab `n` times.
        b'I' => {
            let count = parse_csi_u16(params).unwrap_or(1).clamp(1, 256);
            for _ in 0..count {
                screen.push(b'\t');
            }
        }
        // CBT (`CSI n Z`): cursor backward tabulation `n` times -> CHA (`CSI c G`).
        b'Z' => {
            let target = cbt_target_col(prev_col, params, size.1);
            screen.extend_from_slice(format!("\x1b[{}G", target + 1).as_bytes());
        }
        // SGR (`CSI ... m`): normalize colon subparameters and strip
        // unsupported codes (like 9/29/58/59) that cause vt100 to abort the
        // rest of the SGR sequence.
        b'm' if needs_sgr_normalization(params) => {
            emit_normalized_sgr(params, screen);
        }
        _ => {
            screen.extend_from_slice(b"\x1b[");
            screen.extend_from_slice(params);
            screen.push(final_byte);
        }
    }
}

fn cbt_target_col(col: u16, params: &[u8], cols: u16) -> u16 {
    if cols == 0 {
        return 0;
    }
    let cur = col.min(cols - 1);
    if cur == 0 {
        return 0;
    }
    let count = parse_csi_u16(params).unwrap_or(1).max(1);
    let tab_idx = (cur - 1) / 8;
    tab_idx.saturating_sub(count - 1) * 8
}

fn parse_csi_u16(params: &[u8]) -> Option<u16> {
    if params.is_empty() {
        return None;
    }
    std::str::from_utf8(params).ok()?.parse::<u16>().ok()
}

fn needs_sgr_normalization(params: &[u8]) -> bool {
    params.contains(&b':')
        || params
            .split(|&b| b == b';')
            .any(|p| matches!(p, b"9" | b"29" | b"58" | b"59"))
}

fn emit_normalized_sgr(params: &[u8], screen: &mut Vec<u8>) {
    let mut out_parts: Vec<String> = Vec::new();
    let parts: Vec<&[u8]> = params.split(|&b| b == b';').collect();
    let mut i = 0;
    while i < parts.len() {
        let part = parts[i];
        if part.contains(&b':') {
            let sub: Vec<&[u8]> = part.split(|&b| b == b':').collect();
            match sub.as_slice() {
                // `38:2:[cs]:r:g:b` or `48:2:[cs]:r:g:b`
                [kind @ (b"38" | b"48"), b"2", _, r, g, b]
                | [kind @ (b"38" | b"48"), b"2", r, g, b] => {
                    out_parts.push(format!(
                        "{};2;{};{};{}",
                        String::from_utf8_lossy(kind),
                        String::from_utf8_lossy(r),
                        String::from_utf8_lossy(g),
                        String::from_utf8_lossy(b),
                    ));
                }
                // `38:5:idx` or `48:5:idx`
                [kind @ (b"38" | b"48"), b"5", idx] => {
                    out_parts.push(format!(
                        "{};5;{}",
                        String::from_utf8_lossy(kind),
                        String::from_utf8_lossy(idx),
                    ));
                }
                // Styled underline `4:0`..`4:5`
                [b"4", style] => {
                    if *style == b"0" {
                        out_parts.push("24".to_string());
                    } else {
                        out_parts.push("4".to_string());
                    }
                }
                // Underline color `58:...` -> drop so vt100 doesn't abort.
                [b"58", ..] => {}
                _ => {}
            }
            i += 1;
            continue;
        }
        match part {
            // Semicolon-separated underline color `58;2;r;g;b` or `58;5;i`.
            b"58" => {
                if parts.get(i + 1) == Some(&b"2".as_slice()) {
                    i += 5;
                } else if parts.get(i + 1) == Some(&b"5".as_slice()) {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b"9" | b"29" | b"59" => {
                i += 1;
            }
            _ => {
                out_parts.push(String::from_utf8_lossy(part).into_owned());
                i += 1;
            }
        }
    }
    if !out_parts.is_empty() {
        screen.extend_from_slice(b"\x1b[");
        screen.extend_from_slice(out_parts.join(";").as_bytes());
        screen.push(b'm');
    }
}

fn osc_query_response(body: &[u8], terminator: &[u8]) -> Option<Vec<u8>> {
    let prefix = match body {
        b"10;?" => b"\x1b]10;rgb:ffff/ffff/ffff".as_slice(),
        b"11;?" => b"\x1b]11;rgb:0000/0000/0000".as_slice(),
        _ => return None,
    };
    let mut resp = Vec::with_capacity(prefix.len() + terminator.len());
    resp.extend_from_slice(prefix);
    resp.extend_from_slice(terminator);
    Some(resp)
}

/// Builds the response to a terminal query, if it is one that the server can
/// answer on behalf of the real terminal.
fn device_query_response(
    params: &[u8],
    final_byte: u8,
    cell_px: (u16, u16),
    kitty_clipboard: bool,
    size: (u16, u16),
    cursor: (u16, u16),
    in_sync_update: bool,
) -> Option<Vec<u8>> {
    match (params, final_byte) {
        // CSI 16 t: character cell size in pixels.
        (b"16", b't') => {
            let (cell_w, cell_h) = cell_px;
            (cell_w > 0 && cell_h > 0).then(|| format!("\x1b[6;{cell_h};{cell_w}t").into_bytes())
        }
        // CSI 14 t: pane size in pixels.
        (b"14", b't') => {
            let (cell_w, cell_h) = cell_px;
            if cell_w == 0 || cell_h == 0 {
                return None;
            }
            let (rows, cols) = size;
            let w = u32::from(cell_w) * u32::from(cols);
            let h = u32::from(cell_h) * u32::from(rows);
            Some(format!("\x1b[4;{h};{w}t").into_bytes())
        }
        // CSI c / CSI 0 c: primary device attributes (DA). Answer as a VT100-style
        // terminal with advanced video, which is what icat's support
        // detection waits for.
        (b"" | b"0", b'c') => Some(b"\x1b[?1;2c".to_vec()),
        // CSI > ... c: secondary device attributes (DA2).
        ([b'>', ..], b'c') => Some(b"\x1b[>0;0;0c".to_vec()),
        // CSI 5 n: device status report (DSR) -> terminal OK.
        (b"5", b'n') => Some(b"\x1b[0n".to_vec()),
        // CSI 6 n: cursor position report (CPR) -> 1-based row;col.
        (b"6", b'n') => {
            let (row, col) = cursor;
            Some(format!("\x1b[{};{}R", row.saturating_add(1), col.saturating_add(1)).into_bytes())
        }
        // CSI ? 2026 $ p: DECRQM for synchronized output.
        (b"?2026$", b'p') => {
            let state = if in_sync_update { 1 } else { 2 };
            Some(format!("\x1b[?2026;{state}$y").into_bytes())
        }
        // CSI ? 2027 $ p: DECRQM for grapheme clustering (not supported by vt100).
        (b"?2027$", b'p') => Some(b"\x1b[?2027;0$y".to_vec()),
        // CSI ? 5522 $ p: DECRQM for Kitty clipboard protocol.
        (b"?5522$", b'p') => {
            let state = if kitty_clipboard { 2 } else { 0 };
            Some(format!("\x1b[?5522;{state}$y").into_bytes())
        }
        // CSI ? u: kitty keyboard protocol query -> disabled.
        (b"?", b'u') => Some(b"\x1b[?0u".to_vec()),
        _ => None,
    }
}

/// Answers a kitty graphics protocol capability query (`a=q`). Direct
/// transmission is reported as supported; file/shared-memory transmission is
/// rejected with an error so clients fall back to in-band streaming, which is
/// the only mechanism that works across the client/server split. Returns
/// `None` for everything else (transmissions, placements, ...) which should be
/// passed through to the real terminal.
fn answer_graphics_query(apc: &[u8]) -> Option<Vec<u8>> {
    let body = apc.strip_prefix(b"\x1b_G")?;
    let body = body.strip_suffix(b"\x1b\\")?;
    let control = match body.iter().position(|&b| b == b';') {
        Some(p) => &body[..p],
        None => body,
    };

    let mut action = None;
    let mut id: Option<&[u8]> = None;
    let mut transmission = None;
    for pair in control.split(|&b| b == b',') {
        if let Some(eq) = pair.iter().position(|&b| b == b'=') {
            match &pair[..eq] {
                b"a" => action = Some(&pair[eq + 1..]),
                b"i" => id = Some(&pair[eq + 1..]),
                b"t" => transmission = Some(&pair[eq + 1..]),
                _ => {}
            }
        }
    }

    if action? != b"q" {
        return None;
    }
    let is_direct = transmission.is_none_or(|t| t == b"d");
    let mut response = Vec::new();
    response.extend_from_slice(b"\x1b_G");
    if let Some(id) = id {
        response.extend_from_slice(b"i=");
        response.extend_from_slice(id);
    }
    if is_direct {
        response.extend_from_slice(b";OK\x1b\\");
    } else {
        response.extend_from_slice(b";EBADF:Failed to read image data\x1b\\");
    }
    Some(response)
}

/// Serializes every scrolled-out row of the pane's main screen with its
/// formatting escape sequences (one line per grid row, `\r\n` separated) so
/// the client can rebuild the same history in its own parser. The currently
/// visible rows are not included; they arrive via `state_formatted`.
///
/// Scrollback offset 0 shows the bottom of the screen; `total` is the number
/// of scrolled-out rows. The walk starts at the top (offset `total`) and works
/// down, taking only the history portion of each window.
fn serialize_history<CB: vt100::Callbacks>(parser: &mut vt100::Parser<CB>) -> Vec<u8> {
    let screen = parser.screen_mut();
    screen.set_scrollback(usize::MAX);
    let total = screen.scrollback();
    screen.set_scrollback(0);
    let (rows, cols) = screen.size();

    let mut out = Vec::new();
    let mut start = 0usize;
    while start < total {
        screen.set_scrollback(total - start);
        let take = (total - start).min(usize::from(rows));
        for line in screen.rows_formatted(0, cols).take(take) {
            out.extend_from_slice(&line);
            out.extend_from_slice(b"\r\n");
        }
        start += take;
    }
    screen.set_scrollback(0);
    out
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Appends enough blank lines that, once a client overwrites the visible area
/// with the `state` bytes, the whole history has scrolled into the client
/// parser's scrollback.
///
/// Feeding `L` single-row lines into a `rows`-row grid leaves exactly
/// `max(0, L - rows + 1)` rows of scrollback (the trailing `\r\n` of the last
/// line leaves a blank bottom row), so padding the `total` history lines with
/// `rows - 1` blanks makes the client's scrollback hold exactly `total` rows.
fn pad_scrollback(mut history: Vec<u8>, rows: u16) -> Vec<u8> {
    for _ in 0..usize::from(rows.saturating_sub(1)) {
        history.extend_from_slice(b"\r\n");
    }
    history
}

fn xterm_modifier(modifiers: KeyModifiers) -> Option<u8> {
    let mut m = 1u8;
    if modifiers.contains(KeyModifiers::SHIFT) {
        m += 1;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        m += 2;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        m += 4;
    }
    (m > 1).then_some(m)
}

fn encode_ctrl_char(c: char) -> Option<u8> {
    match c {
        '@' | ' ' | '2' => Some(0x00),
        'a'..='z' => Some((c as u8 - b'a') + 1),
        'A'..='Z' => Some((c as u8 - b'A') + 1),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' | '~' => Some(0x1e),
        '_' | '7' | '/' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

fn shifted_char(c: char) -> Option<char> {
    Some(match c {
        'a'..='z' => c.to_ascii_uppercase(),
        '0' => ')',
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '`' => '~',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        _ => return None,
    })
}

fn encode_key_event(key_event: KeyEvent, application_cursor: bool) -> Option<Vec<u8>> {
    if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
        return None;
    }

    let modifiers = key_event.modifiers;
    let alt = modifiers.contains(KeyModifiers::ALT);
    let ctrl = modifiers.contains(KeyModifiers::CONTROL);
    let shift = modifiers.contains(KeyModifiers::SHIFT);

    let mut out = Vec::new();

    match key_event.code {
        KeyCode::Char(c) => {
            let c = if shift {
                shifted_char(c).unwrap_or(c)
            } else {
                c
            };
            if alt {
                out.push(0x1b);
            }
            if ctrl {
                if let Some(b) = encode_ctrl_char(c) {
                    out.push(b);
                } else {
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        KeyCode::Enter => {
            if let Some(m) = xterm_modifier(modifiers) {
                // Modified Enter (Shift/Ctrl/Alt+Enter) has no legacy
                // encoding; report it as a generic CSI-u key so programs that
                // understand the extended keyboard protocol see the modifier.
                out.extend_from_slice(format!("\x1b[13;{m}u").as_bytes());
            } else {
                out.push(b'\r');
            }
        }
        KeyCode::Tab => {
            if shift {
                out.extend_from_slice(b"\x1b[Z");
            } else {
                if alt {
                    out.push(0x1b);
                }
                out.push(b'\t');
            }
        }
        KeyCode::BackTab => {
            out.extend_from_slice(b"\x1b[Z");
        }
        KeyCode::Esc => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x1b);
        }
        KeyCode::Null => {
            if alt {
                out.push(0x1b);
            }
            out.push(0x00);
        }
        KeyCode::Up
        | KeyCode::Down
        | KeyCode::Right
        | KeyCode::Left
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::KeypadBegin => {
            let letter = match key_event.code {
                KeyCode::Up => 'A',
                KeyCode::Down => 'B',
                KeyCode::Right => 'C',
                KeyCode::Left => 'D',
                KeyCode::Home => 'H',
                KeyCode::End => 'F',
                KeyCode::KeypadBegin => 'E',
                _ => unreachable!(),
            };
            if let Some(m) = xterm_modifier(modifiers) {
                out.extend_from_slice(format!("\x1b[1;{m}{letter}").as_bytes());
            } else if application_cursor {
                out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1b[{letter}").as_bytes());
            }
        }
        KeyCode::Insert | KeyCode::Delete | KeyCode::PageUp | KeyCode::PageDown => {
            let code = match key_event.code {
                KeyCode::Insert => 2,
                KeyCode::Delete => 3,
                KeyCode::PageUp => 5,
                KeyCode::PageDown => 6,
                _ => unreachable!(),
            };
            if let Some(m) = xterm_modifier(modifiers) {
                out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes());
            } else {
                out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
            }
        }
        KeyCode::F(n) => match n {
            1..=4 => {
                let letter = match n {
                    1 => 'P',
                    2 => 'Q',
                    3 => 'R',
                    4 => 'S',
                    _ => unreachable!(),
                };
                if let Some(m) = xterm_modifier(modifiers) {
                    out.extend_from_slice(format!("\x1b[1;{m}{letter}").as_bytes());
                } else {
                    out.extend_from_slice(format!("\x1bO{letter}").as_bytes());
                }
            }
            5..=20 => {
                let code = match n {
                    5 => 15,
                    6 => 17,
                    7 => 18,
                    8 => 19,
                    9 => 20,
                    10 => 21,
                    11 => 23,
                    12 => 24,
                    13 => 25,
                    14 => 26,
                    15 => 28,
                    16 => 29,
                    17 => 31,
                    18 => 32,
                    19 => 33,
                    20 => 34,
                    _ => unreachable!(),
                };
                if let Some(m) = xterm_modifier(modifiers) {
                    out.extend_from_slice(format!("\x1b[{code};{m}~").as_bytes());
                } else {
                    out.extend_from_slice(format!("\x1b[{code}~").as_bytes());
                }
            }
            _ => return None,
        },
        KeyCode::CapsLock
        | KeyCode::ScrollLock
        | KeyCode::NumLock
        | KeyCode::PrintScreen
        | KeyCode::Pause
        | KeyCode::Menu
        | KeyCode::Media(_)
        | KeyCode::Modifier(_) => return None,
    }

    Some(out)
}

fn mouse_button_code(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    }
}

fn encode_mouse_event(
    mouse_event: MouseEvent,
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let allowed = match mode {
        MouseProtocolMode::None => false,
        MouseProtocolMode::Press => matches!(
            mouse_event.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ),
        MouseProtocolMode::PressRelease => matches!(
            mouse_event.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::Up(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ),
        MouseProtocolMode::ButtonMotion => matches!(
            mouse_event.kind,
            MouseEventKind::Down(_)
                | MouseEventKind::Up(_)
                | MouseEventKind::Drag(_)
                | MouseEventKind::ScrollUp
                | MouseEventKind::ScrollDown
                | MouseEventKind::ScrollLeft
                | MouseEventKind::ScrollRight
        ),
        MouseProtocolMode::AnyMotion => true,
    };

    if !allowed {
        return None;
    }

    let mut cb = match mouse_event.kind {
        MouseEventKind::Down(button) => mouse_button_code(button),
        MouseEventKind::Up(button) => match encoding {
            MouseProtocolEncoding::Sgr => mouse_button_code(button),
            MouseProtocolEncoding::Default | MouseProtocolEncoding::Utf8 => 3,
        },
        MouseEventKind::Drag(button) => 32 + mouse_button_code(button),
        MouseEventKind::Moved => 35,
        MouseEventKind::ScrollUp => 64,
        MouseEventKind::ScrollDown => 65,
        MouseEventKind::ScrollLeft => 66,
        MouseEventKind::ScrollRight => 67,
    };

    if mouse_event.modifiers.contains(KeyModifiers::SHIFT) {
        cb |= 4;
    }
    if mouse_event.modifiers.contains(KeyModifiers::ALT) {
        cb |= 8;
    }
    if mouse_event.modifiers.contains(KeyModifiers::CONTROL) {
        cb |= 16;
    }

    let x = mouse_event.column.saturating_add(1);
    let y = mouse_event.row.saturating_add(1);

    match encoding {
        MouseProtocolEncoding::Sgr => {
            let suffix = if matches!(mouse_event.kind, MouseEventKind::Up(_)) {
                'm'
            } else {
                'M'
            };
            Some(format!("\x1b[<{cb};{x};{y}{suffix}").into_bytes())
        }
        MouseProtocolEncoding::Default => {
            if x > 223 || y > 223 {
                return None;
            }
            Some(vec![0x1b, b'[', b'M', cb + 32, x as u8 + 32, y as u8 + 32])
        }
        MouseProtocolEncoding::Utf8 => {
            if x > 2015 || y > 2015 {
                return None;
            }
            let mut out = Vec::with_capacity(9);
            out.extend_from_slice(b"\x1b[M");
            let mut buf = [0u8; 4];
            for val in [u32::from(cb) + 32, u32::from(x) + 32, u32::from(y) + 32] {
                let ch = char::from_u32(val)?;
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            Some(out)
        }
    }
}

impl Widget for &ProjectionTerm {
    fn render(self, area: ratatui::prelude::Rect, buf: &mut ratatui::prelude::Buffer) {
        let parser = self.parser.lock().unwrap();
        let widget = PseudoTerminal::new(parser.screen());
        widget.render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf, process::Command, time::Instant};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn systemd_scope_mock_child() {
        let Ok(mode) = std::env::var("HARP_SCOPE_MOCK_CHILD") else {
            return;
        };
        let cwd = std::env::current_dir().unwrap();
        let quick = ProjectionTerm::with_command(80, 24, "./quick$exit", &cwd).unwrap();
        wait_for_projection(|| quick.is_exited());
        assert!(
            quick
                .parser
                .lock()
                .unwrap()
                .screen()
                .contents()
                .contains("quick")
        );
        assert_eq!(quick.systemd_scope.is_some(), mode == "scoped");
        if mode == "scoped" {
            assert!(
                quick
                    .parser
                    .lock()
                    .unwrap()
                    .screen()
                    .contents()
                    .contains("descendant stopped")
            );
        }
        drop(quick);

        let log = std::env::var_os("HARP_SCOPE_MOCK_STOP_LOG").unwrap();
        if mode == "scoped" {
            for (command, explicit_close) in
                [("nested/interactive", true), ("./interactive", false)]
            {
                let mut term = ProjectionTerm::with_command(80, 24, command, &cwd).unwrap();
                wait_for_projection(|| {
                    term.parser
                        .lock()
                        .unwrap()
                        .screen()
                        .contents()
                        .contains("interactive")
                });
                assert!(!term.is_exited());
                if explicit_close {
                    term.force_close();
                    wait_for_projection(|| term.is_exited());
                    drop(term);
                } else {
                    // Scope stop must not wait for the terminal writer lock.
                    let writer = Arc::clone(&term.writer);
                    let guard = writer.lock().unwrap();
                    let dropping = thread::spawn(move || drop(term));
                    wait_for_projection(|| fs::read_to_string(&log).unwrap().lines().count() >= 3);
                    drop(guard);
                    dropping.join().unwrap();
                }
            }
            wait_for_projection(|| fs::read_to_string(&log).unwrap().lines().count() >= 3);
            for program in ["./nonexistent", "./non-executable", "./bad-interpreter"] {
                assert!(
                    ProjectionTerm::with_command(80, 24, program, &cwd).is_err(),
                    "invalid program {program} should fail synchronously"
                );
            }
        } else if mode == "slow" {
            wait_for_projection(|| !fs::read_to_string(&log).unwrap().is_empty());
        }
    }

    fn wait_for_projection(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for projection"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn systemd_scope_and_direct_fallback_are_mockable() {
        struct MockDirectory(PathBuf);
        impl Drop for MockDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let mut random = [0; 8];
        getrandom::fill(&mut random).unwrap();
        let root = std::env::temp_dir().join(format!(
            "harp-scope-test-{:016x}",
            u64::from_ne_bytes(random)
        ));
        fs::create_dir(&root).unwrap();
        let root = MockDirectory(root);
        let bin = root.0.join("bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(bin.join("nested")).unwrap();
        let launcher_only = root.0.join("launcher-only");
        let cleanup_only = root.0.join("cleanup-only");
        fs::create_dir(&launcher_only).unwrap();
        fs::create_dir(&cleanup_only).unwrap();
        let systemd_run = r#"#!/bin/sh
[ "$1 $2 $3 $4 $5 $6" = '--user --scope --quiet --send-sighup --collect --description=Harp projection' ] || exit 2
case "$7 $8" in '--unit=harp-projection-'*.scope' --') ;; *) exit 2 ;; esac
export HARP_SCOPE_MOCK_UNIT=${7#--unit=}
printf '%s\n' "$HARP_SCOPE_MOCK_UNIT" >> "$HARP_SCOPE_MOCK_RUN_LOG"
case "$HARP_SCOPE_MOCK_CHILD" in
    denied) echo 'scope startup denied'; exit 1 ;;
    slow)
        trap '' HUP
        release="$HARP_SCOPE_MOCK_RELEASE_DIR/$HARP_SCOPE_MOCK_UNIT"
        i=0
        while [ ! -f "$release" ] && [ "$i" -lt 500 ]; do
            /bin/sleep 0.02
            i=$((i + 1))
        done
        ;;
esac
shift 8
exec "$@"
"#;
        let systemctl = r#"#!/bin/sh
[ "$1 $2 $3" = '--user --no-block stop' ] || exit 2
: > "$HARP_SCOPE_MOCK_RELEASE_DIR/$4"
printf '%s\n' "$4" >> "$HARP_SCOPE_MOCK_STOP_LOG"
"#;
        let projection = r#"#!/bin/sh
printf '%s|%s|%s|%s\n' "$HARP_SCOPE_MOCK_UNIT" "${0##*/}" "$TERM" "$PWD" >> "$HARP_SCOPE_MOCK_PROJECTION_LOG"
release="$HARP_SCOPE_MOCK_RELEASE_DIR/$HARP_SCOPE_MOCK_UNIT"
wait_for_stop() {
    i=0
    while [ ! -f "$release" ] && [ "$i" -lt 250 ]; do
        /bin/sleep 0.02
        i=$((i + 1))
    done
    if [ -f "$release" ]; then echo 'descendant stopped'; fi
}
case "$0" in
    *interactive) echo interactive; wait_for_stop ;;
    *)
        echo quick
        if [ -n "$HARP_SCOPE_MOCK_UNIT" ]; then
            (
                trap '' HUP
                : > "$release.ready"
                wait_for_stop
            ) &
            while [ ! -f "$release.ready" ]; do /bin/sleep 0.02; done
        fi
        exit 1
        ;;
esac
"#;
        for (path, contents) in [
            (bin.join("systemd-run"), systemd_run),
            (bin.join("systemctl"), systemctl),
            (root.0.join("interactive"), projection),
            (bin.join("nested/interactive"), projection),
            (root.0.join("quick$exit"), projection),
            (
                root.0.join("bad-interpreter"),
                "#!/nonexistent/harp-test-interpreter\n",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(root.0.join("non-executable"), projection).unwrap();
        fs::copy(bin.join("systemd-run"), launcher_only.join("systemd-run")).unwrap();
        fs::copy(bin.join("systemctl"), cleanup_only.join("systemctl")).unwrap();
        for (mode, path) in [
            ("scoped", &bin),
            ("denied", &bin),
            ("missing-launcher", &cleanup_only),
            ("missing-cleanup", &launcher_only),
            ("slow", &bin),
        ] {
            let run_log = root.0.join(format!("{mode}-run.log"));
            let stop_log = root.0.join(format!("{mode}-stop.log"));
            let projection_log = root.0.join(format!("{mode}-projection.log"));
            for log in [&run_log, &stop_log, &projection_log] {
                fs::write(log, "").unwrap();
            }
            let output = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "projections::tests::systemd_scope_mock_child"])
                .current_dir(&root.0)
                .env("PATH", path)
                .env("HARP_SCOPE_MOCK_CHILD", mode)
                .env("HARP_SCOPE_MOCK_RUN_LOG", &run_log)
                .env("HARP_SCOPE_MOCK_STOP_LOG", &stop_log)
                .env("HARP_SCOPE_MOCK_PROJECTION_LOG", &projection_log)
                .env("HARP_SCOPE_MOCK_RELEASE_DIR", &root.0)
                .env_remove("HARP_SCOPE_MOCK_UNIT")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let run_log = fs::read_to_string(run_log).unwrap();
            let started: Vec<_> = run_log.lines().collect();
            let stop_log = fs::read_to_string(stop_log).unwrap();
            let mut stopped: Vec<_> = stop_log.lines().collect();
            let projection_log = fs::read_to_string(projection_log).unwrap();
            let expected =
                |unit, program| format!("{unit}|{program}|xterm-256color|{}\n", root.0.display());
            if mode == "scoped" {
                assert_eq!(started.len(), 6);
                assert_eq!(
                    projection_log,
                    expected(started[0], "quick$exit")
                        + &expected(started[1], "interactive")
                        + &expected(started[2], "interactive")
                );
                let mut started = started[..3].to_vec();
                stopped.sort_unstable();
                started.sort_unstable();
                assert!(started.windows(2).all(|pair| pair[0] != pair[1]));
                assert_eq!(stopped, started);
            } else {
                assert_eq!(
                    started.len(),
                    usize::from(matches!(mode, "denied" | "slow"))
                );
                if mode == "slow" {
                    assert_eq!(stopped, started);
                } else {
                    assert!(stopped.is_empty());
                }
                assert_eq!(projection_log, expected("", "quick$exit"));
            }
        }
    }

    #[test]
    fn encodes_basic_chars_and_modifiers() {
        assert_eq!(
            encode_key_event(key(KeyCode::Char('a'), KeyModifiers::NONE), false),
            Some(b"a".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Char('c'), KeyModifiers::CONTROL), false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Char('C'), KeyModifiers::CONTROL), false),
            Some(vec![0x03])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Char('f'), KeyModifiers::ALT), false),
            Some(b"\x1bf".to_vec())
        );
        assert_eq!(
            encode_key_event(
                key(
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL | KeyModifiers::ALT
                ),
                false
            ),
            Some(vec![0x1b, 0x03])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Char(' '), KeyModifiers::CONTROL), false),
            Some(vec![0x00])
        );
    }

    #[test]
    fn encodes_enter_backspace_tab_esc() {
        assert_eq!(
            encode_key_event(key(KeyCode::Enter, KeyModifiers::NONE), false),
            Some(b"\r".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Enter, KeyModifiers::ALT), false),
            Some(b"\x1b[13;3u".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Enter, KeyModifiers::SHIFT), false),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            encode_key_event(
                key(KeyCode::Enter, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
                false
            ),
            Some(b"\x1b[13;6u".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Backspace, KeyModifiers::NONE), false),
            Some(vec![0x7f])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Backspace, KeyModifiers::CONTROL), false),
            Some(vec![0x08])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Backspace, KeyModifiers::ALT), false),
            Some(vec![0x1b, 0x7f])
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Tab, KeyModifiers::NONE), false),
            Some(b"\t".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::BackTab, KeyModifiers::SHIFT), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Esc, KeyModifiers::NONE), false),
            Some(vec![0x1b])
        );
    }

    #[test]
    fn encodes_arrows_and_navigation_keys() {
        assert_eq!(
            encode_key_event(key(KeyCode::Up, KeyModifiers::NONE), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Up, KeyModifiers::NONE), true),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Right, KeyModifiers::CONTROL), false),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Home, KeyModifiers::NONE), false),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::End, KeyModifiers::NONE), true),
            Some(b"\x1bOF".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::Delete, KeyModifiers::NONE), false),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::PageUp, KeyModifiers::SHIFT), false),
            Some(b"\x1b[5;2~".to_vec())
        );
    }

    #[test]
    fn encodes_function_keys_and_ignores_release() {
        assert_eq!(
            encode_key_event(key(KeyCode::F(1), KeyModifiers::NONE), false),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::F(5), KeyModifiers::NONE), false),
            Some(b"\x1b[15~".to_vec())
        );
        assert_eq!(
            encode_key_event(key(KeyCode::F(12), KeyModifiers::CONTROL), false),
            Some(b"\x1b[24;5~".to_vec())
        );

        let mut release = key(KeyCode::Char('a'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        assert_eq!(encode_key_event(release, false), None);

        let mut repeat = key(KeyCode::Char('a'), KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        assert_eq!(encode_key_event(repeat, false), Some(b"a".to_vec()));
    }

    #[test]
    fn encodes_mouse_events() {
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 9,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            encode_mouse_event(down, MouseProtocolMode::None, MouseProtocolEncoding::Sgr),
            None
        );
        assert_eq!(
            encode_mouse_event(down, MouseProtocolMode::Press, MouseProtocolEncoding::Sgr),
            Some(b"\x1b[<0;10;5M".to_vec())
        );

        let up = MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 9,
            row: 4,
            modifiers: KeyModifiers::NONE,
        };
        assert_eq!(
            encode_mouse_event(
                up,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Sgr
            ),
            Some(b"\x1b[<0;10;5m".to_vec())
        );
        assert_eq!(
            encode_mouse_event(
                up,
                MouseProtocolMode::PressRelease,
                MouseProtocolEncoding::Default
            ),
            Some(vec![0x1b, b'[', b'M', 35, 42, 37])
        );
    }

    #[test]
    fn scrollback_serialization_rebuilds_history_in_a_fresh_parser() {
        let mut server = vt100::Parser::new(4, 20, SCROLLBACK_LINES);
        for i in 0..20 {
            server.process(format!("line {i:02}\r\n").as_bytes());
        }
        let (rows, _) = server.screen().size();
        let history = serialize_history(&mut server);
        let state = server.screen().state_formatted();
        let payload = pad_scrollback(history, rows);

        // Simulate the client: rebuild a fresh parser from the payload, then
        // apply the visible state on top.
        let mut client = vt100::Parser::new(4, 20, SCROLLBACK_LINES);
        client.process(&payload);
        client.process(&state);

        // The rebuilt parser must hold exactly as many history rows as the
        // server's parser does.
        server.screen_mut().set_scrollback(usize::MAX);
        let total = server.screen().scrollback();
        server.screen_mut().set_scrollback(0);
        client.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(client.screen().scrollback(), total);
        client.screen_mut().set_scrollback(0);

        // The visible bottom matches the server's current screen.
        assert_eq!(client.screen().contents(), server.screen().contents());

        // Scrolling both to the top shows the same oldest content.
        client.screen_mut().set_scrollback(usize::MAX);
        server.screen_mut().set_scrollback(usize::MAX);
        assert_eq!(client.screen().contents(), server.screen().contents());
        assert!(client.screen().contents().starts_with("line 00\nline 01"));
    }

    #[test]
    fn scrollback_snapshot_skips_resending_unchanged_history() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new("/").to_path_buf());
        let term = ProjectionTerm::with_command(20, 4, "true", &cwd).unwrap();
        let (_, _, _, first, _, _) = term.state_snapshot();
        let (_, _, _, second, _, _) = term.state_snapshot();
        // "true" writes nothing, but the first snapshot still pads the
        // (empty) history; the second must report no change.
        assert!(!first.is_empty());
        assert!(second.is_empty());
    }

    fn feed_split(
        chunks: &[&[u8]],
        cell_px: (u16, u16),
        size: (u16, u16),
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        feed_split_with_clipboard(chunks, cell_px, false, size)
    }

    fn feed_split_with_clipboard(
        chunks: &[&[u8]],
        cell_px: (u16, u16),
        kitty_clipboard: bool,
        size: (u16, u16),
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut filter = PassthroughFilter::new();
        let mut screen = Vec::new();
        let mut passthrough = Vec::new();
        let mut responses = Vec::new();
        for chunk in chunks {
            filter.feed(
                chunk,
                &mut screen,
                &mut passthrough,
                &mut responses,
                cell_px,
                kitty_clipboard,
                size,
                (0, 0),
            );
        }
        (screen, passthrough, responses)
    }

    #[test]
    fn passthrough_filter_translates_hpa_hvp_rep_cht_and_colon_sgr() {
        // HPA (`) -> CHA (G), HVP (f) -> CUP (H), REP (b) repeats last char.
        let (screen, _, _) = feed_split(
            &["\x1b[6`─\x1b[3b\x1b[2;4f\x1b[38:2::10:20:30;4:3;9mX\x1b[m".as_bytes()],
            (10, 20),
            (24, 80),
        );
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&screen);
        let s = parser.screen();
        // Row 0, cols 5..9 (1-based col 6) should have 4 '─' characters.
        assert_eq!(s.cell(0, 5).unwrap().contents(), "─");
        assert_eq!(s.cell(0, 8).unwrap().contents(), "─");
        // Row 1, col 3 (1-based 2;4) should have 'X' with RGB(10,20,30) and underline.
        let x_cell = s.cell(1, 3).unwrap();
        assert_eq!(x_cell.contents(), "X");
        assert_eq!(x_cell.fgcolor(), vt100::Color::Rgb(10, 20, 30));
        assert!(x_cell.underline());
    }

    #[test]
    fn passthrough_filter_translates_cbt_backward_tab() {
        // Start at 1-based col 26 (0-based 25), `\x1b[Z` -> col 24 (1-based 25),
        // `\x1b[2Z` from col 25 -> col 16 (25 -> 24 -> 16), `\x1b[Z` from col 1 -> col 0.
        let (screen, _, _) = feed_split(
            &[b"\x1b[26GA\x1b[ZB\x1b[2ZC\x1b[1GD\x1b[ZE"],
            (10, 20),
            (24, 80),
        );
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&screen);
        let s = parser.screen();
        // 'A' at col 25, then CBT 1 from col 26 -> col 24 ('B'), then CBT 2 from col 25 -> col 16 ('C').
        assert_eq!(s.cell(0, 25).unwrap().contents(), "A");
        assert_eq!(s.cell(0, 24).unwrap().contents(), "B");
        assert_eq!(s.cell(0, 16).unwrap().contents(), "C");
        // 'D' at col 0 advances to col 1, then CBT 1 from col 1 -> col 0 overwrites 'D' with 'E'.
        assert_eq!(s.cell(0, 0).unwrap().contents(), "E");

        // CBT from pending wrap on an 80-column screen (cursor at col 80 -> 79 -> 72).
        let mut input = vec![b'x'; 80];
        input.extend_from_slice(b"\x1b[Z!");
        let (screen, _, _) = feed_split(&[&input], (10, 20), (24, 80));
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&screen);
        assert_eq!(parser.screen().cell(0, 72).unwrap().contents(), "!");
    }

    #[test]
    fn passthrough_filter_answers_modern_tui_queries_and_sync_output() {
        let (screen, _, responses) = feed_split(
            &[b"\x1b[?2026$p\x1b[?2027$p\x1b]11;?\x07\x1b[?u\x1b[6n\x1b[?2026hhi\x1b[?2026l"],
            (10, 20),
            (24, 80),
        );
        assert_eq!(
            responses,
            b"\x1b[?2026;2$y\x1b[?2027;0$y\x1b]11;rgb:0000/0000/0000\x07\x1b[?0u\x1b[1;1R"
        );
        assert_eq!(screen, b"hi");
    }

    #[test]
    fn passthrough_filter_keeps_plain_text() {
        let (screen, passthrough, responses) = feed_split(&[b"hello\r\nworld"], (10, 20), (80, 24));
        assert_eq!(screen, b"hello\r\nworld");
        assert!(passthrough.is_empty());
        assert!(responses.is_empty());
    }

    #[test]
    fn passthrough_filter_forwards_graphics_apc() {
        let img = b"\x1b_Gf=100;SGVsbG8=\x1b\\";
        let (screen, passthrough, responses) = feed_split(&[img], (10, 20), (80, 24));
        assert_eq!(passthrough, img);
        assert!(screen.is_empty());
        assert!(responses.is_empty());
    }

    #[test]
    fn passthrough_filter_handles_apc_split_across_reads() {
        let img: &[u8] = b"\x1b_Gm=1;AAAA\x1b\\";
        let (screen, passthrough, _) =
            feed_split(&[&img[..7], &img[7..12], &img[12..]], (10, 20), (80, 24));
        assert_eq!(passthrough, img);
        assert!(screen.is_empty());
    }

    #[test]
    fn passthrough_filter_answers_cell_size_query() {
        let (screen, passthrough, responses) = feed_split(&[b"\x1b[16t"], (12, 24), (80, 24));
        assert_eq!(responses, b"\x1b[6;24;12t");
        assert!(screen.is_empty());
        assert!(passthrough.is_empty());
    }

    #[test]
    fn passthrough_filter_answers_device_attributes() {
        let (screen, passthrough, responses) = feed_split(&[b"\x1b[c"], (12, 24), (80, 24));
        assert_eq!(responses, b"\x1b[?1;2c");
        assert!(screen.is_empty());
        assert!(passthrough.is_empty());
    }

    #[test]
    fn passthrough_filter_answers_graphics_query_but_not_transmissions() {
        // Direct query (a=q,t=d,i=1) -> OK, not forwarded.
        let (screen, passthrough, responses) = feed_split(
            &[b"\x1b_Ga=q,i=1,t=d,s=1,v=1,f=24,S=3;MTIz\x1b\\"],
            (12, 24),
            (80, 24),
        );
        assert_eq!(responses, b"\x1b_Gi=1;OK\x1b\\");
        assert!(screen.is_empty());
        assert!(passthrough.is_empty());

        // File/shared-memory queries -> error (so clients use stream mode).
        let (_, _, responses) = feed_split(
            &[b"\x1b_Ga=q,i=2,t=s,s=1,v=1,f=24,S=3;MTIz\x1b\\"],
            (12, 24),
            (80, 24),
        );
        assert_eq!(
            responses,
            b"\x1b_Gi=2;EBADF:Failed to read image data\x1b\\"
        );

        // A real transmission (a=T) is not a query -> forwarded unchanged.
        let (_, passthrough, responses) = feed_split(
            &[b"\x1b_Ga=T,f=100,q=2,s=8,v=8,m=1;AAAA\x1b\\"],
            (12, 24),
            (80, 24),
        );
        assert_eq!(passthrough, b"\x1b_Ga=T,f=100,q=2,s=8,v=8,m=1;AAAA\x1b\\");
        assert!(responses.is_empty());
    }

    #[test]
    fn passthrough_filter_answers_pane_size_query() {
        // size is (rows, cols) = 24 rows x 80 cols; cell is 12x24 px.
        let (screen, _, responses) = feed_split(&[b"\x1b[14t"], (12, 24), (24, 80));
        // pane pixels = 12*80 x 24*24 = 960 x 576
        assert_eq!(responses, b"\x1b[4;576;960t");
        assert!(screen.is_empty());
    }

    #[test]
    fn passthrough_filter_leaves_other_csi_and_osc_alone() {
        let (screen, passthrough, responses) =
            feed_split(&[b"\x1b[31mred\x1b[0m\x1b]0;title\x07"], (12, 24), (80, 24));
        assert_eq!(screen, b"\x1b[31mred\x1b[0m\x1b]0;title\x07");
        assert!(passthrough.is_empty());
        assert!(responses.is_empty());
    }

    #[test]
    fn term_forwards_graphics_and_answers_size_queries() {
        let cwd = std::env::temp_dir();
        let script_path = cwd.join("harp_graphics_test.sh");
        let script = r#"#!/bin/bash
printf '\033_Gf=100;SGVsbG8=\033\\'
printf '\033[16t'
r=''
while IFS= read -rn1 c; do
  r="$r$c"
  [ "$c" = t ] && break
done
printf 'RESP:%s\n' "$r"
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let program = script_path.display().to_string();

        let mut term = ProjectionTerm::with_command(80, 24, &program, &cwd).unwrap();
        term.set_cell_size(12, 24).unwrap();

        // Give the child time to emit the graphics code and query.
        std::thread::sleep(Duration::from_millis(500));

        // The graphics APC must have been captured for forwarding to the real
        // terminal instead of being fed to the screen parser.
        assert_eq!(term.take_passthrough(), b"\x1b_Gf=100;SGVsbG8=\x1b\\");

        // The cell-size query must have been answered back into the pty: the
        // child's read loop only finishes once it sees a response ending in
        // 't', and it then prints RESP:.
        let (_, _, state, _, _, _) = term.state_snapshot();
        let mut parser = vt100::Parser::new(24, 80, 0);
        parser.process(&state);
        let contents = parser.screen().contents();
        assert!(
            contents.contains("RESP:"),
            "child should have received the size answer, got: {contents:?}"
        );

        let _ = std::fs::remove_file(&script_path);
    }

    #[test]
    fn title_callbacks_track_osc_titles_and_clear_on_empty() {
        let mut parser = vt100::Parser::new_with_callbacks(24, 80, 0, TitleCallbacks::default());
        assert_eq!(parser.callbacks().title(), None);

        parser.process(b"\x1b]0;build: app\x07");
        assert_eq!(parser.callbacks().title(), Some("build: app"));

        parser.process(b"\x1b]2;vim main.rs\x1b\\");
        assert_eq!(parser.callbacks().title(), Some("vim main.rs"));

        // Ensure PassthroughFilter preserves ST-terminated OSC sequences cleanly for vt100.
        let (screen, _, _) = feed_split(&[b"\x1b]2;filtered-st\x1b\\"], (12, 24), (80, 24));
        assert_eq!(screen, b"\x1b]2;filtered-st\x1b\\");
        parser.process(&screen);
        assert_eq!(parser.callbacks().title(), Some("filtered-st"));

        // Clearing window title falls back to icon_name if set, or None if cleared via OSC 0.
        parser.process(b"\x1b]0;\x07");
        assert_eq!(parser.callbacks().title(), None);

        // OSC 1 alone sets icon_name as fallback when window_title is unset.
        parser.process(b"\x1b]1;short\x07");
        assert_eq!(parser.callbacks().title(), Some("short"));

        // Control characters are stripped and whitespace-only titles are ignored.
        parser.process(b"\x1b]2;  hello\nworld  \x07");
        assert_eq!(parser.callbacks().title(), Some("helloworld"));
        parser.process(b"\x1b]0;   \x07");
        assert_eq!(parser.callbacks().title(), None);
    }

    #[test]
    fn term_updates_title_from_osc_sequence() {
        let cwd = std::env::temp_dir();
        let script_path = cwd.join("harp_title_test.sh");
        let script = "#!/bin/bash\nprintf '\\033]2;custom-pane-title\\007'\nsleep 0.2\n";
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();
        let program = script_path.display().to_string();

        let term = ProjectionTerm::with_command(80, 24, &program, &cwd).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(term.title(), "custom-pane-title");

        let _ = std::fs::remove_file(&script_path);
    }

    #[test]
    fn builtin_projection_streams_output_and_sets_osc_title() {
        let term = ProjectionTerm::with_builtin(40, 10, "Builtin", |mut stream, _closed| {
            let _ = stream.write_all(b"\x1b]2;Debug Log\x07hello builtin\r\n");
            let _ = stream.flush();
            std::thread::sleep(Duration::from_millis(200));
        })
        .unwrap();

        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(term.title(), "Debug Log");

        let (_, _, state, _, _, _) = term.state_snapshot();
        let mut parser = vt100::Parser::new(10, 40, 0);
        parser.process(&state);
        assert!(parser.screen().contents().contains("hello builtin"));
    }

    #[test]
    fn passthrough_filter_forwards_osc52_writes_of_any_size_and_ignores_reads() {
        // Short BEL-terminated OSC 52 write (e.g. `printf '\033]52;c;%s\a' ...`).
        let short = b"\x1b]52;c;SGVsbG8=\x07";
        let (screen, passthrough, responses) = feed_split(&[short], (12, 24), (24, 80));
        assert!(screen.is_empty());
        assert!(responses.is_empty());
        assert_eq!(passthrough, short);

        // Large (> 64 bytes) ST-terminated OSC 52 write split across reads.
        let mut big = b"\x1b]52;c;".to_vec();
        big.extend_from_slice(&b"QUJD".repeat(200));
        big.extend_from_slice(b"\x1b\\");
        let chunks: Vec<&[u8]> = big.chunks(17).collect();
        let (screen, passthrough, _) = feed_split(&chunks, (12, 24), (24, 80));
        assert!(screen.is_empty());
        assert_eq!(passthrough, big);

        // OSC 52 read query (`?`) is swallowed so it never leaks to host stdin.
        let (screen, passthrough, _) = feed_split(&[b"\x1b]52;c;?\x07"], (12, 24), (24, 80));
        assert!(screen.is_empty());
        assert!(passthrough.is_empty());
    }

    #[test]
    fn passthrough_filter_forwards_osc5522_or_translates_fallback() {
        let write_seq = crate::clipboard::encode_osc5522_write(b"kitty-clip");
        let chunks: Vec<&[u8]> = write_seq.chunks(13).collect();

        // Host supports Kitty OSC 5522 -> forwarded verbatim + DONE reply to child.
        let (screen, passthrough, responses) =
            feed_split_with_clipboard(&chunks, (12, 24), true, (24, 80));
        assert!(screen.is_empty());
        assert_eq!(passthrough, write_seq);
        assert_eq!(responses, b"\x1b]5522;type=write:status=DONE\x1b\\");

        // Host does NOT support Kitty OSC 5522 -> translated to OSC 52 + DONE reply.
        let (screen, passthrough, responses) =
            feed_split_with_clipboard(&chunks, (12, 24), false, (24, 80));
        assert!(screen.is_empty());
        assert_eq!(
            passthrough,
            crate::clipboard::encode_osc52_write(b"kitty-clip")
        );
        assert_eq!(responses, b"\x1b]5522;type=write:status=DONE\x1b\\");
    }
}
