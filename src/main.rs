use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    io::Write,
    path::PathBuf,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags,
    ModifierKeyCode, MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use ratatui::{
    DefaultTerminal, Frame,
    layout::{Constraint, Direction, Layout, Position, Rect},
    prelude::Buffer,
    widgets::{Block, Clear, Paragraph, Widget},
};
use tui_term::vt100;

mod clipboard;
mod config;
mod crypto;
mod debug;
mod drag;
mod keybinds;
mod picker;
mod projection_scope;
mod projections;
mod protocol;
mod scopes;
mod selection;
mod server;
mod switcher;
mod view;

use clipboard::ClipboardProtocol;
use drag::Drag;
use keybinds::{Action, KeyOutcome, KeybindState};
use picker::{PickerAction, ScopePicker};
use projections::{Mode, ProjectionStatus, SCROLLBACK_LINES};
use protocol::{
    ClientMsg, HostInfo, NavDir, RemoteScopeSpec, ScopeSnapshot, ServerMsg, SnapshotNode,
};
use scopes::NavDirection;
use selection::{CopyAction, CopyMode, PaneSelection, parser_total_scrollback};
use switcher::{RenameAction, RenameModal, ScopeSwitcher, SwitcherAction};
use view::{SnapshotView, hit_pane, pane_at, pane_content_rect, pane_outer_rect};

struct PendingRename {
    scope_id: u64,
    modal: RenameModal,
}

struct App {
    client: server::ClientConnection,
    local_server_addr: String,
    hosts: Vec<HostInfo>,
    host_prompt: Option<String>,
    askpass_broker: server::AskpassBroker,
    askpass_prompt: Option<server::AskpassRequest>,
    askpass_visible: bool,
    queued_askpass: VecDeque<server::AskpassRequest>,
    askpass_value: String,
    peer_tx: Sender<(HostInfo, Result<server::ClientConnection>)>,
    peer_rx: Receiver<(HostInfo, Result<server::ClientConnection>)>,
    connecting_hosts: HashSet<String>,
    pending_create_host: Option<String>,
    mode: Mode,
    status: ProjectionStatus,
    default_cwd: PathBuf,
    terminal_area: Rect,
    workspace_area: Rect,
    snapshot: Option<ScopeSnapshot>,
    parsers: HashMap<usize, vt100::Parser>,
    scrollback_totals: HashMap<usize, usize>,
    picker: Option<ScopePicker>,
    switcher: Option<ScopeSwitcher>,
    rename: Option<PendingRename>,
    selection: Option<PaneSelection>,
    copy_mode: Option<CopyMode>,
    drag: Option<Drag>,
    /// Per-projection scrollback view offset (rows above the bottom).
    scroll: HashMap<usize, usize>,
    /// Previous local left click `(when, pane_id, col, row, click_count)`,
    /// used to recognize double-clicks (word) and triple-clicks (line).
    last_click: Option<(Instant, usize, u16, u16, u8)>,
    keybinds: KeybindState,
    exit: bool,
}

impl App {
    fn new(
        client: server::ClientConnection,
        hosts: Vec<HostInfo>,
        local_server_addr: String,
        area: Rect,
    ) -> Result<Self> {
        let mode = Mode::Managing;
        let default_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let terminal_area = Rect::new(area.x, area.y, area.width.max(1), area.height.max(1));
        let workspace_area = Rect::new(
            area.x,
            area.y,
            area.width.max(1),
            area.height.saturating_sub(1).max(1),
        );

        let askpass_broker = server::AskpassBroker::new(std::env::current_exe()?)?;
        let (peer_tx, peer_rx) = mpsc::channel();
        let mut app = Self {
            client,
            local_server_addr,
            hosts,
            host_prompt: None,
            askpass_broker,
            askpass_prompt: None,
            askpass_visible: false,
            queued_askpass: VecDeque::new(),
            askpass_value: String::new(),
            peer_tx,
            peer_rx,
            connecting_hosts: HashSet::new(),
            pending_create_host: None,
            mode,
            status: ProjectionStatus::new(mode),
            default_cwd: default_cwd.clone(),
            terminal_area,
            workspace_area,
            snapshot: None,
            parsers: HashMap::new(),
            scrollback_totals: HashMap::new(),
            picker: None,
            switcher: None,
            rename: None,
            selection: None,
            copy_mode: None,
            drag: None,
            scroll: HashMap::new(),
            last_click: None,
            keybinds: KeybindState::new(),
            exit: false,
        };
        app.client.send(&ClientMsg::ListScopes)?;
        match app.client.recv::<ServerMsg>()? {
            ServerMsg::Scopes(scopes) if scopes.is_empty() && app.hosts.is_empty() => {
                app.create_new_scope()?;
            }
            ServerMsg::Scopes(scopes) => {
                app.switcher = Some(ScopeSwitcher::with_hosts(
                    scopes,
                    app.hosts.clone(),
                    0,
                    false,
                ));
            }
            ServerMsg::Error(e) => {
                app.status.set_error(Some(e));
            }
            _ => {}
        }

        let saved_hosts = app.hosts.clone();
        for host in saved_hosts {
            app.start_peer_connection(host);
        }

        Ok(app)
    }

    fn start_peer_connection(&mut self, host: HostInfo) {
        if self.connecting_hosts.contains(&host.ssh_host) {
            if self.askpass_prompt.is_some() {
                self.askpass_visible = true;
                self.status.set_error(None);
            }
            return;
        }
        if self.client.peer_connected(&host.ssh_host) {
            return;
        }
        self.connecting_hosts.insert(host.ssh_host.clone());
        let tx = self.peer_tx.clone();
        let config = self.askpass_broker.config();
        let local_addr = self.local_server_addr.clone();
        thread::spawn(move || {
            let result = server::connect_ssh_with_askpass(&host.ssh_host, &config, &local_addr);
            let _ = tx.send((host, result));
        });
    }

    fn process_background(&mut self) -> io::Result<()> {
        while let Some(request) = self.askpass_broker.try_recv() {
            if self.askpass_prompt.is_some() {
                self.queued_askpass.push_back(request);
            } else {
                self.askpass_prompt = Some(request);
                self.askpass_visible = true;
            }
        }
        while let Ok((host, result)) = self.peer_rx.try_recv() {
            self.connecting_hosts.remove(&host.ssh_host);
            match result {
                Ok(connection) => {
                    if let Err(error) = self.client.add_peer_connection(host.clone(), connection) {
                        self.status.set_error(Some(error.to_string()));
                    } else if self.pending_create_host.as_deref() == Some(&host.ssh_host) {
                        self.status.set_error(None);
                        self.pending_create_host = None;
                        self.create_scope_on(host.ssh_host.clone())?;
                    } else {
                        self.status.set_error(None);
                    }
                }
                Err(error) => {
                    self.status
                        .set_error(Some(format!("{}: {error}", host.name)));
                    if self.pending_create_host.as_deref() == Some(&host.ssh_host) {
                        self.pending_create_host = None;
                    }
                }
            }
            if self.switcher.is_some() || self.snapshot.is_none() {
                self.open_switcher(false)?;
            }
        }
        if self.askpass_prompt.is_none() {
            self.askpass_prompt = self.queued_askpass.pop_front();
            if self.askpass_prompt.is_some() {
                self.askpass_visible = true;
            }
        }
        Ok(())
    }

    fn set_mode(&mut self, mode: Mode) {
        self.cancel_drag();
        self.reset_keybinds();
        self.mode = mode;
        self.status.set_mode(mode);
        if mode == Mode::Interacting
            && self
                .selection
                .as_ref()
                .is_some_and(|sel| self.pane_captures_mouse(sel.pane_id))
        {
            self.selection = None;
        }
    }

    fn reset_keybinds(&mut self) {
        self.keybinds.reset();
        self.sync_status_chord();
    }

    fn sync_status_chord(&mut self) {
        self.status.set_chord(
            self.keybinds.breadcrumbs(),
            self.keybinds.current_bindings(),
        );
    }

    fn cancel_drag(&mut self) {
        if let Some(drag) = &mut self.drag {
            drag.cancel();
        }
    }

    /// Exact screen region occupied by the pane grid (`chunks[0]` in `render`),
    /// accounting for the current height of the bottom status / which-key bar.
    fn current_pane_area(&self) -> Rect {
        let status_height = if self.copy_mode.is_some() {
            1
        } else {
            self.status
                .height(self.terminal_area.width)
                .min(self.terminal_area.height.saturating_sub(1).max(1))
        };
        Layout::new(
            Direction::Vertical,
            [Constraint::Fill(1), Constraint::Length(status_height)],
        )
        .split(self.terminal_area)[0]
    }

    fn activate_pane_if_needed(&mut self, id: usize) -> io::Result<()> {
        let Some(snap) = &self.snapshot else {
            return Ok(());
        };
        if snap.focused_id == id {
            return Ok(());
        }
        self.client.send(&ClientMsg::ActivateProjection {
            scope_id: snap.scope_id,
            projection_id: id,
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)
    }

    fn handle_layout_mouse(&mut self, mouse: MouseEvent) -> io::Result<bool> {
        let pane_area = self.current_pane_area();
        let Some(snap) = &self.snapshot else {
            return Ok(false);
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.drag = Drag::start(snap, pane_area, mouse);
                if self.drag.is_some() {
                    self.selection = None;
                    self.copy_mode = None;
                    self.last_click = None;
                    return Ok(true);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if let Some(drag) = &mut self.drag => {
                drag.track(mouse);
                return Ok(true);
            }
            MouseEventKind::Up(MouseButton::Left) if let Some(drag) = self.drag.take() => {
                if drag.scope_id() != snap.scope_id {
                    return Ok(true);
                }
                let message = if let Some(destination) = drag.destination(snap, pane_area, mouse) {
                    ClientMsg::DropProjection {
                        scope_id: snap.scope_id,
                        source_id: drag.source(),
                        target_id: destination.target,
                        action: destination.action,
                        whole_stack: drag.whole_stack(),
                    }
                } else if drag.is_click(mouse) {
                    ClientMsg::ActivateProjection {
                        scope_id: snap.scope_id,
                        projection_id: drag.source(),
                    }
                } else {
                    return Ok(true);
                };
                self.client.send(&message)?;
                let reply = self.client.recv::<ServerMsg>()?;
                self.handle_server_reply(reply)?;
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    fn handle_tab_click(&mut self, mouse: MouseEvent) -> io::Result<bool> {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return Ok(false);
        }
        let pane_area = self.current_pane_area();
        let Some(snap) = &self.snapshot else {
            return Ok(false);
        };
        let Some(pane) = hit_pane(
            &snap.root,
            pane_area,
            Position::new(mouse.column, mouse.row),
        ) else {
            return Ok(false);
        };
        let Some((id, _)) = pane.tab else {
            return Ok(false);
        };
        self.selection = None;
        self.copy_mode = None;
        self.last_click = None;
        self.client.send(&ClientMsg::ActivateProjection {
            scope_id: snap.scope_id,
            projection_id: id,
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)?;
        Ok(true)
    }

    fn apply_snapshot(&mut self, snap: ScopeSnapshot) {
        if self
            .drag
            .as_ref()
            .is_some_and(|drag| drag.scope_id() != snap.scope_id)
        {
            self.cancel_drag();
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|prev| prev.scope_id != snap.scope_id)
        {
            self.selection = None;
            self.copy_mode = None;
        }
        // Offsets are measured from the bottom. When new output adds rows to
        // history, increase a scrolled-up pane's offset by the same amount so
        // its current content stays anchored instead of drifting toward the
        // bottom as snapshots arrive.
        let previous_totals: HashMap<_, _> = self
            .parsers
            .iter_mut()
            .map(|(&id, parser)| (id, parser_total_scrollback(parser)))
            .collect();
        let mut active_ids = Vec::new();
        self.sync_parsers(&snap.root, &mut active_ids);
        self.parsers.retain(|id, _| active_ids.contains(id));
        self.scroll.retain(|id, _| active_ids.contains(id));
        self.scrollback_totals
            .retain(|id, _| active_ids.contains(id));
        if self
            .selection
            .as_ref()
            .is_some_and(|sel| !active_ids.contains(&sel.pane_id))
        {
            self.selection = None;
        }
        if let Some(sel_pane) = self.selection.as_ref().map(|sel| sel.pane_id) {
            let prev_capturing = self.pane_captures_mouse(sel_pane);
            let next_capturing = snapshot_mouse_capture(&snap.root, sel_pane).unwrap_or(false);
            if next_capturing && (self.mode == Mode::Interacting || !prev_capturing) {
                self.selection = None;
            }
        }
        if self
            .copy_mode
            .as_ref()
            .is_some_and(|cm| !active_ids.contains(&cm.pane_id))
        {
            self.copy_mode = None;
        }

        let owner_idx = (snap.scope_id >> 48) as usize;
        let owner = owner_idx
            .checked_sub(1)
            .and_then(|idx| self.client.peer_name(idx));
        self.status.set_scope_name(Some(owner.map_or_else(
            || snap.scope_name.clone(),
            |host| format!("{host} · {}", snap.scope_name),
        )));
        self.snapshot = Some(snap);

        // Refresh scrollback totals and re-apply saved scroll positions.
        for (&id, parser) in &mut self.parsers {
            let total = parser_total_scrollback(parser);
            self.scrollback_totals.insert(id, total);
            let offset = self.scroll.entry(id).or_insert(0);
            if *offset > 0 {
                let previous = previous_totals.get(&id).copied().unwrap_or(total);
                *offset = offset.saturating_add(total.saturating_sub(previous));
            }
            *offset = (*offset).min(total);
            parser.screen_mut().set_scrollback(*offset);
        }
    }

    fn sync_parsers(&mut self, node: &SnapshotNode, active_ids: &mut Vec<usize>) {
        match node {
            SnapshotNode::Leaf {
                id,
                name: _,
                cols,
                rows,
                state,
                scrollback,
                alternate_screen: _,
                mouse_capture: _,
            } => {
                active_ids.push(*id);
                self.upsert_parser(*id, *cols, *rows, state, scrollback);
            }
            SnapshotNode::Split { children, .. } => {
                for child in children {
                    self.sync_parsers(&child.node, active_ids);
                }
            }
            SnapshotNode::Tabs { pages, .. } => {
                for page in pages {
                    active_ids.push(page.id);
                    self.upsert_parser(
                        page.id,
                        page.cols,
                        page.rows,
                        &page.state,
                        &page.scrollback,
                    );
                }
            }
        }
    }

    /// Keeps one persistent parser per projection. A non-empty `scrollback`
    /// means the server's history changed and the parser must be rebuilt from
    /// scratch (scrollback can't be appended incrementally). Otherwise the
    /// existing parser is resized if needed and the visible state applied on
    /// top, which leaves its scrollback untouched.
    fn upsert_parser(&mut self, id: usize, cols: u16, rows: u16, state: &[u8], scrollback: &[u8]) {
        const RESET_INPUT_MODES: &[u8] =
            b"\x1b[?9l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b>";

        let rows = rows.max(1);
        let cols = cols.max(1);
        if !scrollback.is_empty() {
            let mut parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
            parser.process(scrollback);
            parser.process(state);
            self.parsers.insert(id, parser);
            return;
        }
        match self.parsers.get_mut(&id) {
            Some(parser) => {
                let (prows, pcols) = parser.screen().size();
                if (prows, pcols) != (rows, cols) {
                    parser.screen_mut().set_size(rows, cols);
                }
                // `vt100::Screen::state_formatted` omits reset codes when an
                // input mode returns to its default (`None`), so clear sticky
                // modes first before replaying `state`.
                parser.process(RESET_INPUT_MODES);
                parser.process(state);
            }
            None => {
                let mut parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
                parser.process(state);
                self.parsers.insert(id, parser);
            }
        }
    }

    fn handle_server_reply(&mut self, reply: ServerMsg) -> io::Result<()> {
        match reply {
            ServerMsg::Snapshot(snap) => {
                self.status.set_error(None);
                // Forward escape sequences the server couldn't render (kitty
                // graphics protocol) to the real terminal for display.
                let scope_id = snap.scope_id;
                let revision = snap.revision;
                if !snap.passthrough.is_empty() {
                    let mut stdout = io::stdout().lock();
                    let _ = stdout.write_all(snap.passthrough.as_bytes());
                    let _ = stdout.flush();
                }
                self.apply_snapshot(snap);
                self.client.subscribe(scope_id, revision)?;
            }
            ServerMsg::PushSnapshot(_) | ServerMsg::PushScopeClosed(_) => {}
            ServerMsg::Unchanged => {}
            ServerMsg::Ok | ServerMsg::Version { .. } => {}
            ServerMsg::ScopeClosed => {
                self.cancel_drag();
                self.snapshot = None;
                self.status.set_scope_name(None);
                self.selection = None;
                self.copy_mode = None;
                self.parsers.clear();
                self.scrollback_totals.clear();
                self.scroll.clear();
                self.client.send(&ClientMsg::ListScopes)?;
                match self.client.recv::<ServerMsg>()? {
                    ServerMsg::Scopes(scopes) if !scopes.is_empty() || !self.hosts.is_empty() => {
                        self.set_mode(Mode::Managing);
                        self.switcher = Some(ScopeSwitcher::with_hosts(
                            scopes,
                            self.hosts.clone(),
                            0,
                            false,
                        ));
                    }
                    _ => {
                        self.exit = true;
                    }
                }
            }
            ServerMsg::Error(e) => {
                self.status.set_error(Some(e));
            }
            ServerMsg::Scopes(scopes) => {
                self.cancel_drag();
                self.snapshot = None;
                self.parsers.clear();
                self.scrollback_totals.clear();
                self.scroll.clear();
                self.selection = None;
                self.copy_mode = None;
                if scopes.is_empty() && self.hosts.is_empty() {
                    self.status.set_scope_name(None);
                    self.exit = true;
                } else {
                    self.set_mode(Mode::Managing);
                    self.switcher = Some(ScopeSwitcher::with_hosts(
                        scopes,
                        self.hosts.clone(),
                        0,
                        false,
                    ));
                }
            }
            ServerMsg::Hosts(hosts) => {
                self.hosts = hosts;
            }
        }
        Ok(())
    }

    fn create_new_scope(&mut self) -> io::Result<()> {
        self.client.send(&ClientMsg::CreateScope {
            cwd: self.default_cwd.clone(),
            cols: self.workspace_area.width,
            rows: self.workspace_area.height,
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)
    }

    fn create_scope_on(&mut self, host: String) -> io::Result<()> {
        self.client.send(&ClientMsg::CreateScopeOn {
            host,
            cwd: self.default_cwd.clone(),
            cols: self.workspace_area.width,
            rows: self.workspace_area.height,
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)
    }

    fn attach_scope(&mut self, scope_id: u64) -> io::Result<()> {
        self.client.send(&ClientMsg::AttachScope {
            scope_id,
            cols: self.workspace_area.width,
            rows: self.workspace_area.height,
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)
    }

    fn open_switcher(&mut self, allow_cancel: bool) -> io::Result<()> {
        self.client.send(&ClientMsg::ListScopes)?;
        match self.client.recv::<ServerMsg>()? {
            ServerMsg::Scopes(scopes) => {
                let scope_id = self.snapshot.as_ref().map(|s| s.scope_id);
                let mut switcher =
                    ScopeSwitcher::with_hosts(scopes, self.hosts.clone(), 0, allow_cancel);
                if let Some(scope_id) = scope_id {
                    switcher.select_scope(scope_id);
                }
                self.switcher = Some(switcher);
            }
            ServerMsg::Error(e) => self.status.set_error(Some(e)),
            _ => {}
        }
        Ok(())
    }

    /// Pastes the OS clipboard into the focused projection.
    ///
    /// Reading the clipboard keeps the paste entirely inside harp, so the
    /// terminal emulator's "sanitize or not" confirmation dialog never shows
    /// up. The text is sanitized before being injected, mirroring kitty's
    /// sanitize paste action.
    fn paste_from_clipboard(&mut self) -> io::Result<()> {
        let Some(text) = clipboard::clipboard_get().map(|t| clipboard::sanitize_for_paste(&t))
        else {
            return Ok(());
        };
        if text.is_empty() {
            return Ok(());
        }
        let Some(snap) = &self.snapshot else {
            return Ok(());
        };
        self.client.send(&ClientMsg::Input {
            scope_id: snap.scope_id,
            event: Event::Paste(text),
        })?;
        let reply = self.client.recv::<ServerMsg>()?;
        self.handle_server_reply(reply)
    }

    /// True when a projection is on its alternate screen (vim, less, ...),
    /// where there is no scrollback and scrolling is left to the program.
    fn pane_in_alternate_screen(&self, id: usize) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|snap| snapshot_alternate_screen(&snap.root, id))
            .unwrap_or(false)
    }

    /// True when the foreground application in `id` has enabled terminal mouse
    /// reporting (`?9h` / `?1000h` / `?1002h` / `?1003h`).
    fn pane_captures_mouse(&self, id: usize) -> bool {
        self.snapshot
            .as_ref()
            .and_then(|snap| snapshot_mouse_capture(&snap.root, id))
            .unwrap_or_else(|| {
                self.parsers.get(&id).is_some_and(|parser| {
                    parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
                })
            })
    }

    /// Scrolls `id`'s view by `delta` rows. Offset 0 is the bottom of the
    /// screen; positive `delta` scrolls up into history, negative toward it.
    fn scroll_pane(&mut self, id: usize, delta: i64) {
        let Some(parser) = self.parsers.get_mut(&id) else {
            return;
        };
        let total = parser_total_scrollback(parser);
        self.scrollback_totals.insert(id, total);
        let offset = i64::try_from(*self.scroll.get(&id).unwrap_or(&0))
            .unwrap_or_default()
            .saturating_add(delta)
            .clamp(0, i64::try_from(total).unwrap_or_default()) as usize;
        self.scroll.insert(id, offset);
        parser.screen_mut().set_scrollback(offset);
    }

    /// Scrolls `id`'s view by one page worth of rows.
    fn scroll_pane_page(&mut self, id: usize, dir: i64) {
        let page = self
            .parsers
            .get(&id)
            .map(|p| {
                let (rows, _) = p.screen().size();
                usize::from(rows.saturating_sub(2).max(1))
            })
            .unwrap_or(24);
        self.scroll_pane(id, dir * i64::try_from(page).unwrap_or(24));
    }

    /// Resets `id`'s view to the bottom of the scrollback.
    fn snap_to_bottom(&mut self, id: usize) {
        self.scroll.insert(id, 0);
        if let Some(parser) = self.parsers.get_mut(&id) {
            parser.screen_mut().set_scrollback(0);
        }
    }

    /// Routes a mouse wheel event: in `Mode::Managing` scrolls local history
    /// without disturbing child apps; in `Mode::Interacting` forwards wheel
    /// events when the pane is alternate-screen or capturing mouse events.
    fn handle_wheel(&mut self, mouse: MouseEvent) -> io::Result<()> {
        let pane_area = self.current_pane_area();
        let target = self
            .snapshot
            .as_ref()
            .and_then(|snap| pane_at(&snap.root, pane_area, mouse.column, mouse.row));
        let Some(id) = target else {
            return Ok(());
        };
        if self.mode == Mode::Interacting
            && (self.pane_in_alternate_screen(id) || self.pane_captures_mouse(id))
        {
            return self.forward_event(Event::Mouse(mouse));
        }
        if !self.pane_in_alternate_screen(id) {
            let delta = if mouse.kind == MouseEventKind::ScrollUp {
                3
            } else {
                -3
            };
            self.scroll_pane(id, delta);
        }
        Ok(())
    }

    /// Queues input without waiting on a network round trip. The regular poll
    /// retrieves the resulting snapshot after the remote process responds.
    fn forward_event(&mut self, event: Event) -> io::Result<()> {
        let Some(snap) = &self.snapshot else {
            return Ok(());
        };
        self.client.send(&ClientMsg::InputAsync {
            scope_id: snap.scope_id,
            event,
        })?;
        Ok(())
    }

    /// Copies the active mouse selection, if any, to the host clipboard and
    /// clears the highlight.
    fn copy_active_selection(&mut self) -> bool {
        let Some(sel) = &self.selection else {
            return false;
        };
        if !sel.is_active() {
            return false;
        }
        let Some(parser) = self.parsers.get_mut(&sel.pane_id) else {
            return false;
        };
        let text = sel.extract_text(parser);
        clipboard::clipboard_set(&text);
        self.selection = None;
        true
    }

    fn enter_copy_mode(&mut self) {
        let Some(id) = self.snapshot.as_ref().map(|s| s.focused_id) else {
            return;
        };
        let offset = self.scroll.get(&id).copied().unwrap_or(0);
        let Some(parser) = self.parsers.get_mut(&id) else {
            return;
        };
        self.copy_mode = CopyMode::new(id, parser, offset, self.selection.as_ref());
    }

    /// Event handling while keyboard copy mode is active.
    fn handle_copy_mode_event(&mut self, event: &Event) -> io::Result<()> {
        if let Event::Resize(cols, rows) = event {
            self.terminal_area = Rect::new(0, 0, (*cols).max(1), (*rows).max(1));
            self.workspace_area = Rect::new(0, 0, (*cols).max(1), rows.saturating_sub(1).max(1));
            if let Some(snap) = &self.snapshot {
                self.client.send(&ClientMsg::Resize {
                    scope_id: snap.scope_id,
                    cols: self.workspace_area.width,
                    rows: self.workspace_area.height,
                })?;
                let reply = self.client.recv::<ServerMsg>()?;
                self.handle_server_reply(reply)?;
            }
            return Ok(());
        }

        if let Event::Paste(text) = event {
            self.copy_mode = None;
            return self.forward_event(Event::Paste(text.clone()));
        }

        if let Event::Mouse(mouse) = event {
            if let Some(mode) = &mut self.copy_mode {
                match mouse.kind {
                    MouseEventKind::ScrollUp => mode.scroll_wheel(3),
                    MouseEventKind::ScrollDown => mode.scroll_wheel(-3),
                    _ => {}
                }
            }
            return Ok(());
        }

        let mut leave = CopyLeave::Stay;
        let mut copied: Option<String> = None;

        if let Some(mode) = &mut self.copy_mode
            && let Event::Key(key) = event
            && key.kind != KeyEventKind::Release
        {
            if key.code == KeyCode::Char(' ')
                && key.kind == KeyEventKind::Press
                && key.modifiers.contains(KeyModifiers::CONTROL)
            {
                leave = CopyLeave::Manage;
            } else {
                match mode.handle_key(*key) {
                    CopyAction::None => {}
                    CopyAction::Exit => leave = CopyLeave::Exit,
                    CopyAction::CopyAndExit => {
                        copied = Some(mode.copy_text());
                        leave = CopyLeave::Exit;
                    }
                }
            }
        }

        if let Some(text) = copied {
            clipboard::clipboard_set(&text);
            self.selection = None;
        }

        match leave {
            CopyLeave::Stay => {}
            CopyLeave::Exit => self.copy_mode = None,
            CopyLeave::Manage => {
                self.copy_mode = None;
                self.set_mode(Mode::Managing);
            }
        }
        Ok(())
    }

    /// Handles pane mouse selection gestures according to the active mode:
    /// - `Mode::Managing`: drag/click selection is allowed on **any** pane at
    ///   **any** time (even when the pane's app is capturing mouse events or on
    ///   the alternate screen).
    /// - `Mode::Interacting`: drag/click selection is allowed **only** if the
    ///   target pane's foreground application is not capturing mouse events.
    fn handle_selection_mouse(&mut self, mouse: MouseEvent) -> io::Result<bool> {
        let pane_area = self.current_pane_area();

        // 1. Continue an active drag gesture on its originating pane.
        if self
            .selection
            .as_ref()
            .is_some_and(PaneSelection::is_dragging)
        {
            let pane_id = self.selection.as_ref().unwrap().pane_id;
            let content = self
                .snapshot
                .as_ref()
                .and_then(|snap| pane_content_rect(&snap.root, pane_area, pane_id));

            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Moved => {
                    if let Some(content) = content
                        && content.width > 0
                        && content.height > 0
                    {
                        if !self.pane_in_alternate_screen(pane_id) {
                            if mouse.row < content.y {
                                self.scroll_pane(pane_id, 1);
                            } else if mouse.row >= content.bottom() {
                                self.scroll_pane(pane_id, -1);
                            }
                        }
                        let view_col = mouse
                            .column
                            .saturating_sub(content.x)
                            .min(content.width.saturating_sub(1));
                        let view_row = mouse
                            .row
                            .saturating_sub(content.y)
                            .min(content.height.saturating_sub(1));
                        let offset = self.scroll.get(&pane_id).copied().unwrap_or(0);
                        if let (Some(sel), Some(parser)) =
                            (&mut self.selection, self.parsers.get_mut(&pane_id))
                        {
                            sel.update_drag(parser, offset, view_col, view_row);
                        }
                    }
                    return Ok(true);
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    if !self.pane_in_alternate_screen(pane_id) {
                        let delta = if mouse.kind == MouseEventKind::ScrollUp {
                            3
                        } else {
                            -3
                        };
                        self.scroll_pane(pane_id, delta);
                    }
                    if let Some(content) = content
                        && content.width > 0
                        && content.height > 0
                    {
                        let view_col = mouse
                            .column
                            .saturating_sub(content.x)
                            .min(content.width.saturating_sub(1));
                        let view_row = mouse
                            .row
                            .saturating_sub(content.y)
                            .min(content.height.saturating_sub(1));
                        let offset = self.scroll.get(&pane_id).copied().unwrap_or(0);
                        if let (Some(sel), Some(parser)) =
                            (&mut self.selection, self.parsers.get_mut(&pane_id))
                        {
                            sel.update_drag(parser, offset, view_col, view_row);
                        }
                    }
                    return Ok(true);
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    let keep = self
                        .selection
                        .as_mut()
                        .is_some_and(PaneSelection::finish_drag);
                    if !keep {
                        self.selection = None;
                    }
                    return Ok(true);
                }
                _ => return Ok(true),
            }
        }

        // 2. Starting a new gesture on Left Down.
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return Ok(false);
        }

        let Some(snap) = &self.snapshot else {
            return Ok(false);
        };
        let Some(id) = pane_at(&snap.root, pane_area, mouse.column, mouse.row) else {
            return Ok(false);
        };
        let Some(content) = pane_content_rect(&snap.root, pane_area, id) else {
            return Ok(false);
        };

        // Clicks on non-tab borders focus the pane and clear any selection
        // without forwarding border coordinates to child apps.
        if !content.contains(Position::new(mouse.column, mouse.row)) {
            self.selection = None;
            self.last_click = None;
            self.activate_pane_if_needed(id)?;
            return Ok(true);
        }

        // In Interacting mode, yield to applications that capture mouse events.
        if self.mode == Mode::Interacting && self.pane_captures_mouse(id) {
            self.selection = None;
            self.last_click = None;
            return Ok(false);
        }

        let view_col = mouse.column - content.x;
        let view_row = mouse.row - content.y;
        let now = Instant::now();
        let click_count = match self.last_click {
            Some((last_at, last_id, last_col, last_row, prev_count))
                if last_id == id
                    && last_col.abs_diff(view_col) <= 1
                    && last_row == view_row
                    && now.duration_since(last_at) <= Duration::from_millis(450) =>
            {
                if prev_count >= 3 { 1 } else { prev_count + 1 }
            }
            _ => 1,
        };
        self.last_click = Some((now, id, view_col, view_row, click_count));

        self.activate_pane_if_needed(id)?;

        let offset = self.scroll.get(&id).copied().unwrap_or(0);
        self.selection = self.parsers.get_mut(&id).and_then(|parser| {
            PaneSelection::start_mouse(id, parser, offset, view_col, view_row, click_count)
        });
        Ok(true)
    }

    fn handle_pushed_server_msg(&mut self, msg: ServerMsg) -> io::Result<()> {
        match msg {
            ServerMsg::PushSnapshot(snap) => {
                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|cur| cur.scope_id == snap.scope_id)
                {
                    if !snap.passthrough.is_empty() {
                        let mut stdout = io::stdout().lock();
                        let _ = stdout.write_all(snap.passthrough.as_bytes());
                        let _ = stdout.flush();
                    }
                    self.apply_snapshot(snap);
                }
            }
            ServerMsg::PushScopeClosed(scope_id)
                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|cur| cur.scope_id == scope_id) =>
            {
                self.handle_server_reply(ServerMsg::ScopeClosed)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        enum UiEvent {
            Term(Event),
            Server(ServerMsg),
        }

        let (ui_tx, ui_rx) = mpsc::channel::<UiEvent>();
        let push_tx = ui_tx.clone();
        self.client
            .set_push_callback(std::sync::Arc::new(move |msg| {
                let _ = push_tx.send(UiEvent::Server(msg));
            }));

        if let Some(snap) = &self.snapshot {
            self.client.subscribe(snap.scope_id, snap.revision)?;
        }

        let term_tx = ui_tx;
        thread::spawn(move || {
            while let Ok(ev) = event::read() {
                if term_tx.send(UiEvent::Term(ev)).is_err() {
                    break;
                }
            }
        });

        while !self.exit {
            self.process_background()?;
            if self.exit {
                break;
            }
            terminal.draw(|frame| self.render(frame))?;

            let wait = if !self.connecting_hosts.is_empty() || self.askpass_prompt.is_some() {
                Duration::from_millis(25)
            } else {
                Duration::from_millis(250)
            };

            match ui_rx.recv_timeout(wait) {
                Ok(first) => {
                    let mut term_events = Vec::new();
                    let mut server_pushes = Vec::new();
                    match first {
                        UiEvent::Term(ev) => term_events.push(ev),
                        UiEvent::Server(msg) => server_pushes.push(msg),
                    }
                    while let Ok(ev) = ui_rx.try_recv() {
                        match ev {
                            UiEvent::Term(t) => term_events.push(t),
                            UiEvent::Server(m) => server_pushes.push(m),
                        }
                    }
                    for msg in server_pushes {
                        self.handle_pushed_server_msg(msg)?;
                    }
                    if !term_events.is_empty() {
                        self.handle_events(term_events)?;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        Ok(())
    }

    fn execute_managing_action(&mut self, action: Action) -> io::Result<()> {
        match action {
            Action::Interact => self.set_mode(Mode::Interacting),
            Action::Focus(dir) => {
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::MoveFocus {
                        scope_id: snap.scope_id,
                        dir: to_nav_dir(dir),
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::SplitZsh(dir) => {
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::Split {
                        scope_id: snap.scope_id,
                        dir: to_nav_dir(dir),
                        spec: RemoteScopeSpec {
                            machine: "localhost".to_string(),
                            cwd: self.default_cwd.clone(),
                            program: "zsh".to_string(),
                        },
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::SplitPicker(dir) => {
                self.picker = Some(ScopePicker::new(dir, self.default_cwd.clone()));
            }
            Action::MoveProjection(dir) => {
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::MoveProjection {
                        scope_id: snap.scope_id,
                        dir: to_nav_dir(dir),
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::CloseProjection => {
                if let Some(snap) = &self.snapshot {
                    let scope_id = snap.scope_id;
                    let projection_id = snap.focused_id;
                    self.client.send(&ClientMsg::CloseProjection {
                        scope_id,
                        projection_id,
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::NewTabZsh => {
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::NewTab {
                        scope_id: snap.scope_id,
                        spec: RemoteScopeSpec {
                            machine: "localhost".to_string(),
                            cwd: self.default_cwd.clone(),
                            program: "zsh".to_string(),
                        },
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::NewTabPicker => {
                self.picker = Some(ScopePicker::for_tab(self.default_cwd.clone()));
            }
            Action::SwitchTab(tab_dir) => {
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::SwitchTab {
                        scope_id: snap.scope_id,
                        dir: tab_dir,
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            }
            Action::OpenSwitcher => {
                self.open_switcher(true)?;
            }
            Action::RenameScope => {
                if let Some(snap) = &self.snapshot {
                    self.rename = Some(PendingRename {
                        scope_id: snap.scope_id,
                        modal: RenameModal::new(snap.scope_name.clone()),
                    });
                }
            }
            Action::Detach => {
                self.exit = true;
            }
            Action::Paste => {
                self.paste_from_clipboard()?;
            }
            Action::CopySelection => {
                self.copy_active_selection();
            }
            Action::EnterCopyMode => {
                self.enter_copy_mode();
            }
            Action::ScrollPage(dir) => {
                if let Some(id) = self.snapshot.as_ref().map(|s| s.focused_id) {
                    if self.pane_in_alternate_screen(id) {
                        let code = if dir > 0 {
                            KeyCode::PageUp
                        } else {
                            KeyCode::PageDown
                        };
                        self.forward_event(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))?;
                    } else {
                        self.scroll_pane_page(id, dir.into());
                    }
                }
            }
        }
        Ok(())
    }

    fn render(&self, frame: &mut Frame) {
        frame.render_widget(self, frame.area());
    }

    fn handle_events(&mut self, events: Vec<Event>) -> io::Result<()> {
        for event in events {
            if matches!(event, Event::Resize(..) | Event::Paste(_))
                || matches!(event, Event::Key(KeyEvent { kind: KeyEventKind::Press, code, .. })
                    if !matches!(code, KeyCode::Modifier(_)))
            {
                self.cancel_drag();
            }

            if let Event::Key(KeyEvent {
                code: KeyCode::Modifier(ModifierKeyCode::LeftShift | ModifierKeyCode::RightShift),
                kind,
                ..
            }) = event
                && let Some(drag) = &mut self.drag
            {
                drag.set_shift(kind != KeyEventKind::Release);
            }

            let suppress_mouse = if let Event::Mouse(mouse) = &event
                && self.drag.as_ref().is_some_and(Drag::is_cancelled)
            {
                match mouse.kind {
                    MouseEventKind::Drag(MouseButton::Left) => true,
                    MouseEventKind::Up(MouseButton::Left) => {
                        self.drag = None;
                        true
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.drag = None;
                        false
                    }
                    _ => false,
                }
            } else {
                false
            };

            let reopen_askpass = self.askpass_prompt.is_some()
                && !self.askpass_visible
                && matches!(&event, Event::Key(key)
                    if key.kind == KeyEventKind::Press
                        && key.modifiers == KeyModifiers::NONE
                        && key.code == KeyCode::Char('p'));

            if reopen_askpass {
                self.askpass_visible = true;
                self.status.set_error(None);
            } else if suppress_mouse {
                if self.exit {
                    break;
                }
                continue;
            }

            if self.askpass_prompt.is_some() && self.askpass_visible && !reopen_askpass {
                if let Event::Key(key) = event
                    && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                {
                    match key.code {
                        KeyCode::Esc => {
                            self.askpass_visible = false;
                            self.status.set_error(Some(
                                "SSH authentication paused · press p to reopen".to_string(),
                            ));
                        }
                        KeyCode::Enter => {
                            if let Some(request) = self.askpass_prompt.take() {
                                request.respond(std::mem::take(&mut self.askpass_value));
                            }
                            self.askpass_visible = false;
                            self.status.set_error(None);
                        }
                        KeyCode::Backspace => {
                            self.askpass_value.pop();
                        }
                        KeyCode::Char(ch)
                            if !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                        {
                            self.askpass_value.push(ch);
                        }
                        _ => {}
                    }
                } else if let Event::Paste(text) = event {
                    self.askpass_value
                        .extend(text.chars().filter(|ch| !ch.is_control()));
                }
            } else if reopen_askpass {
                // The p key only reopens the waiting prompt.
            } else if self.host_prompt.is_some() {
                if let Event::Key(key) = event
                    && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat)
                {
                    match key.code {
                        KeyCode::Esc => self.host_prompt = None,
                        KeyCode::Enter => {
                            let ssh_host = self
                                .host_prompt
                                .take()
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                            if !ssh_host.is_empty() {
                                self.client.send(&ClientMsg::AddHost { ssh_host })?;
                                match self.client.recv::<ServerMsg>()? {
                                    ServerMsg::Hosts(found) => {
                                        for host in found {
                                            if !self
                                                .hosts
                                                .iter()
                                                .any(|known| known.ssh_host == host.ssh_host)
                                            {
                                                self.hosts.push(host.clone());
                                            }
                                            self.status.set_error(Some(format!(
                                                "Connecting to {}…",
                                                host.name
                                            )));
                                            self.start_peer_connection(host);
                                        }
                                    }
                                    ServerMsg::Error(error) => self.status.set_error(Some(error)),
                                    _ => {}
                                }
                            } else {
                                self.open_switcher(false)?;
                            }
                        }
                        KeyCode::Backspace => {
                            if let Some(prompt) = &mut self.host_prompt {
                                prompt.pop();
                            }
                        }
                        KeyCode::Char(ch)
                            if !key
                                .modifiers
                                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                        {
                            if let Some(prompt) = &mut self.host_prompt {
                                prompt.push(ch);
                            }
                        }
                        _ => {}
                    }
                } else if let Event::Paste(text) = event
                    && let Some(prompt) = &mut self.host_prompt
                {
                    prompt.extend(text.chars().filter(|ch| !ch.is_control()));
                }
            } else if self.copy_mode.is_some() {
                self.handle_copy_mode_event(&event)?;
            } else if let Event::Resize(cols, rows) = event {
                self.terminal_area = Rect::new(0, 0, cols.max(1), rows.max(1));
                self.workspace_area = Rect::new(0, 0, cols.max(1), rows.saturating_sub(1).max(1));
                if let Some(snap) = &self.snapshot {
                    self.client.send(&ClientMsg::Resize {
                        scope_id: snap.scope_id,
                        cols: self.workspace_area.width,
                        rows: self.workspace_area.height,
                    })?;
                    let reply = self.client.recv::<ServerMsg>()?;
                    self.handle_server_reply(reply)?;
                }
            } else if let Some(rename) = &mut self.rename {
                if let Event::Key(key_event) = event {
                    match rename.modal.handle_key(key_event) {
                        RenameAction::None => {}
                        RenameAction::Cancel => {
                            self.rename = None;
                        }
                        RenameAction::Confirm(name) => {
                            let scope_id = rename.scope_id;
                            self.rename = None;
                            self.client
                                .send(&ClientMsg::RenameScope { scope_id, name })?;
                            let reply = self.client.recv::<ServerMsg>()?;
                            if self.switcher.is_some() {
                                match reply {
                                    ServerMsg::Snapshot(snap) => {
                                        if let Some(switcher) = &mut self.switcher {
                                            switcher.update_scope_name(
                                                snap.scope_id,
                                                snap.scope_name.clone(),
                                            );
                                        }
                                        if self
                                            .snapshot
                                            .as_ref()
                                            .is_some_and(|cur| cur.scope_id == snap.scope_id)
                                        {
                                            self.apply_snapshot(snap);
                                        }
                                    }
                                    ServerMsg::ScopeClosed => {
                                        self.open_switcher(self.snapshot.is_some())?;
                                    }
                                    ServerMsg::Error(e) => {
                                        self.status.set_error(Some(e));
                                    }
                                    _ => {}
                                }
                            } else {
                                self.handle_server_reply(reply)?;
                            }
                        }
                    }
                }
            } else if let Some(switcher) = &mut self.switcher {
                if let Event::Key(key_event) = event {
                    match switcher.handle_key(key_event) {
                        SwitcherAction::None => {}
                        SwitcherAction::Cancel => {
                            if self.snapshot.is_some() {
                                self.switcher = None;
                            } else {
                                self.exit = true;
                            }
                        }
                        SwitcherAction::Attach(id) => {
                            self.switcher = None;
                            self.attach_scope(id)?;
                        }
                        SwitcherAction::Rename(scope_id, current_name) => {
                            self.rename = Some(PendingRename {
                                scope_id,
                                modal: RenameModal::new(current_name),
                            });
                        }
                        SwitcherAction::CreateNew => {
                            self.switcher = None;
                            self.create_new_scope()?;
                        }
                        SwitcherAction::CreateNewOn(host) => {
                            self.switcher = None;
                            if self.client.peer_connected(&host) {
                                self.create_scope_on(host)?;
                            } else if let Some(info) = self
                                .hosts
                                .iter()
                                .find(|item| item.ssh_host == host)
                                .cloned()
                            {
                                self.pending_create_host = Some(host);
                                self.start_peer_connection(info);
                            } else {
                                self.status
                                    .set_error(Some(format!("Unknown SSH host: {host}")));
                            }
                        }
                        SwitcherAction::AddHost => {
                            self.host_prompt = Some(String::new());
                        }
                        SwitcherAction::SaveLayout => {}
                        SwitcherAction::LayoutError(error) => {
                            self.status.set_error(Some(error));
                        }
                    }
                }
            } else if let Some(picker) = &mut self.picker {
                if let Event::Key(key_event) = event {
                    match picker.handle_key(key_event) {
                        PickerAction::None => {}
                        PickerAction::Cancel => {
                            self.picker = None;
                        }
                        PickerAction::Confirm { direction, spec } => {
                            if let Some(snap) = &self.snapshot {
                                self.client.send(&ClientMsg::Split {
                                    scope_id: snap.scope_id,
                                    dir: to_nav_dir(direction),
                                    spec: RemoteScopeSpec {
                                        machine: spec.machine,
                                        cwd: spec.cwd,
                                        program: spec.program,
                                    },
                                })?;
                                match self.client.recv::<ServerMsg>()? {
                                    ServerMsg::Error(err) => {
                                        picker.set_error(Some(format!("Failed to launch: {err}")));
                                    }
                                    reply => {
                                        self.picker = None;
                                        self.handle_server_reply(reply)?;
                                    }
                                }
                            }
                        }
                        PickerAction::ConfirmTab { spec } => {
                            if let Some(snap) = &self.snapshot {
                                self.client.send(&ClientMsg::NewTab {
                                    scope_id: snap.scope_id,
                                    spec: RemoteScopeSpec {
                                        machine: spec.machine,
                                        cwd: spec.cwd,
                                        program: spec.program,
                                    },
                                })?;
                                match self.client.recv::<ServerMsg>()? {
                                    ServerMsg::Error(err) => {
                                        picker.set_error(Some(format!("Failed to launch: {err}")));
                                    }
                                    reply => {
                                        self.picker = None;
                                        self.handle_server_reply(reply)?;
                                    }
                                }
                            }
                        }
                    }
                }
            } else if let Event::Mouse(mouse) = &event
                && ((self.mode == Mode::Managing && self.handle_layout_mouse(*mouse)?)
                    || (self.mode == Mode::Interacting && self.handle_tab_click(*mouse)?))
            {
                // A layout gesture or tab click owns the mouse.
            } else if let Event::Mouse(mouse) = &event
                && self.handle_selection_mouse(*mouse)?
            {
                // A pane selection gesture or border click handled the mouse.
            } else if let Event::Key(key) = &event
                && key.kind == KeyEventKind::Press
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && key.modifiers.contains(KeyModifiers::SHIFT)
                && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
                && self.copy_active_selection()
            {
                // Ctrl+Shift+C copied the active selection in either mode.
            } else {
                match self.mode {
                    Mode::Interacting => match &event {
                        Event::Key(key_event)
                            if matches!(
                                key_event.kind,
                                KeyEventKind::Press | KeyEventKind::Repeat
                            ) && key_event.code == KeyCode::Char(' ')
                                && key_event.modifiers.contains(KeyModifiers::CONTROL) =>
                        {
                            self.set_mode(Mode::Managing);
                        }
                        Event::Mouse(mouse_event)
                            if matches!(
                                mouse_event.kind,
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            ) =>
                        {
                            self.handle_wheel(*mouse_event)?;
                        }
                        Event::Mouse(mouse_event) => {
                            let pane_area = self.current_pane_area();
                            let pos = Position::new(mouse_event.column, mouse_event.row);
                            let forward = self.snapshot.as_ref().is_some_and(|snap| {
                                pane_at(&snap.root, pane_area, pos.x, pos.y).is_some_and(|id| {
                                    self.pane_captures_mouse(id)
                                        && pane_content_rect(&snap.root, pane_area, id)
                                            .is_some_and(|content| content.contains(pos))
                                })
                            });
                            if forward {
                                self.forward_event(event)?;
                            }
                        }
                        Event::Key(key_event)
                            if key_event.kind == KeyEventKind::Press
                                && matches!(
                                    key_event.code,
                                    KeyCode::PageUp | KeyCode::PageDown
                                )
                                && key_event.modifiers == KeyModifiers::NONE =>
                        {
                            let focused = self.snapshot.as_ref().map(|s| s.focused_id);
                            if let Some(id) = focused
                                && self.pane_in_alternate_screen(id)
                            {
                                self.forward_event(event)?;
                            } else if let Some(id) = focused {
                                let dir = if key_event.code == KeyCode::PageUp {
                                    1
                                } else {
                                    -1
                                };
                                self.scroll_pane_page(id, dir.into());
                            }
                        }
                        _ => {
                            let key_release = matches!(
                                &event,
                                Event::Key(k) if k.kind == KeyEventKind::Release
                            );
                            if !key_release {
                                if let Some(id) = self.snapshot.as_ref().map(|s| s.focused_id) {
                                    self.snap_to_bottom(id);
                                }
                                self.forward_event(event)?;
                            }
                        }
                    },
                    Mode::Managing => match &event {
                        Event::Paste(_) => self.forward_event(event)?,
                        Event::Key(key_event)
                            if matches!(
                                key_event.kind,
                                KeyEventKind::Press | KeyEventKind::Repeat
                            ) =>
                        {
                            self.status.set_error(None);
                            if key_event.kind == KeyEventKind::Press
                                && key_event.code == KeyCode::Esc
                                && key_event.modifiers == KeyModifiers::NONE
                                && !self.keybinds.is_in_chord()
                                && self.selection.is_some()
                            {
                                self.selection = None;
                            } else {
                                match self.keybinds.handle_key(*key_event) {
                                    KeyOutcome::Execute(action) => {
                                        self.sync_status_chord();
                                        self.execute_managing_action(action)?;
                                    }
                                    KeyOutcome::EnteredGroup
                                    | KeyOutcome::SteppedBack
                                    | KeyOutcome::Cancelled
                                    | KeyOutcome::Unbound => {
                                        self.sync_status_chord();
                                    }
                                    KeyOutcome::Unhandled => {}
                                }
                            }
                        }
                        Event::Mouse(mouse_event)
                            if matches!(
                                mouse_event.kind,
                                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                            ) =>
                        {
                            self.handle_wheel(*mouse_event)?;
                        }
                        _ => {}
                    },
                }
            }

            if self.exit {
                break;
            }
        }

        Ok(())
    }
}

impl Widget for &App {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let status_height = if self.copy_mode.is_some() {
            1
        } else {
            self.status
                .height(area.width)
                .min(area.height.saturating_sub(1).max(1))
        };
        let chunks = Layout::new(
            Direction::Vertical,
            [Constraint::Fill(1), Constraint::Length(status_height)],
        )
        .split(area);

        if let Some(snap) = &self.snapshot {
            SnapshotView::new(snap, &self.parsers).render(chunks[0], buf);
        }

        if let Some(copy_mode) = &self.copy_mode {
            if let Some(snap) = &self.snapshot
                && let Some(pane_rect) = pane_outer_rect(&snap.root, chunks[0], copy_mode.pane_id)
            {
                copy_mode.render_in_pane(pane_rect, buf);
            }
            copy_mode.render_status(chunks[1], buf);
        } else {
            if let (Some(sel), Some(snap)) = (&self.selection, &self.snapshot)
                && sel.is_active()
                && let Some(inner) = pane_content_rect(&snap.root, chunks[0], sel.pane_id)
                && let Some(parser) = self.parsers.get(&sel.pane_id)
            {
                let total = self
                    .scrollback_totals
                    .get(&sel.pane_id)
                    .copied()
                    .unwrap_or(0);
                let offset = self.scroll.get(&sel.pane_id).copied().unwrap_or(0);
                sel.render_highlight(parser.screen(), total, offset, inner, buf);
            }
            self.status.render(chunks[1], buf);
        }

        if let (Some(drag), Some(snap)) = (&self.drag, &self.snapshot) {
            drag.render(snap, chunks[0], chunks[1], buf);
        }

        if let Some(picker) = &self.picker {
            picker.render(area, buf);
        }
        if let Some(switcher) = &self.switcher {
            switcher.render(area, buf);
        }
        if let Some(rename) = &self.rename {
            rename.modal.render(area, buf);
        }
        if let Some(host) = &self.host_prompt {
            let popup = centered_rect(area, 60, 5);
            Clear.render(popup, buf);
            let block = Block::bordered().title(" Add SSH Host ");
            let inner = block.inner(popup);
            block.render(popup, buf);
            Paragraph::new(format!("{host}_\nEnter to connect · Esc to cancel")).render(inner, buf);
        }
        if self.askpass_visible
            && let Some(request) = &self.askpass_prompt
        {
            let popup = centered_rect(area, 76, 7);
            Clear.render(popup, buf);
            let block = Block::bordered().title(" SSH Credential ");
            let inner = block.inner(popup);
            block.render(popup, buf);
            let masked = "•".repeat(self.askpass_value.chars().count());
            Paragraph::new(format!(
                "{}\n{}_\nEnter to submit · Esc to dismiss (p to reopen)",
                request.prompt, masked
            ))
            .render(inner, buf);
        }
    }
}

/// How copy mode should end after handling an event.
enum CopyLeave {
    Stay,
    Exit,
    Manage,
}

fn snapshot_alternate_screen(node: &SnapshotNode, id: usize) -> Option<bool> {
    match node {
        SnapshotNode::Leaf {
            id: leaf_id,
            alternate_screen,
            ..
        } => (*leaf_id == id).then_some(*alternate_screen),
        SnapshotNode::Split { children, .. } => children
            .iter()
            .find_map(|child| snapshot_alternate_screen(&child.node, id)),
        SnapshotNode::Tabs { pages, .. } => pages
            .iter()
            .find(|page| page.id == id)
            .map(|page| page.alternate_screen),
    }
}

fn snapshot_mouse_capture(node: &SnapshotNode, id: usize) -> Option<bool> {
    match node {
        SnapshotNode::Leaf {
            id: leaf_id,
            mouse_capture,
            ..
        } => (*leaf_id == id).then_some(*mouse_capture),
        SnapshotNode::Split { children, .. } => children
            .iter()
            .find_map(|child| snapshot_mouse_capture(&child.node, id)),
        SnapshotNode::Tabs { pages, .. } => pages
            .iter()
            .find(|page| page.id == id)
            .map(|page| page.mouse_capture),
    }
}

fn to_nav_dir(dir: NavDirection) -> NavDir {
    match dir {
        NavDirection::Up => NavDir::Up,
        NavDirection::Down => NavDir::Down,
        NavDirection::Left => NavDir::Left,
        NavDirection::Right => NavDir::Right,
    }
}

fn centered_rect(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width) / 2,
        area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    )
}

fn main() -> Result<()> {
    if let Some(result) = projection_scope::run_as_helper() {
        return result;
    }
    let args: Vec<String> = std::env::args().collect();
    if std::env::var_os("HARP_ASKPASS_HELPER").is_some() {
        let config = server::AskpassConfig {
            program: std::env::current_exe()?,
            addr: std::env::var("HARP_ASKPASS_ADDR")?,
            token: std::env::var("HARP_ASKPASS_TOKEN")?,
        };
        return server::run_askpass_helper(
            &config,
            args.get(1).map(String::as_str).unwrap_or("SSH credential"),
        );
    }

    let is_server = args.iter().any(|a| a == "--serve");
    if !is_server {
        debug::install_crash_panic_hook("client");
    }

    if let Err(err) = run_main(&args) {
        if !is_server {
            debug::log_crash_event("client", &format!("fatal error: {err:#}"));
        }
        return Err(err);
    }
    Ok(())
}

fn run_main(args: &[String]) -> Result<()> {
    let mut serve = false;
    let mut ensure_server = false;
    let mut ssh_host: Option<String> = None;
    let mut addr = server::DEFAULT_ADDR.to_string();

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--serve" => serve = true,
            "--ensure-server" => ensure_server = true,
            "--ssh" => {
                if let Some(val) = args.get(i + 1) {
                    ssh_host = Some(val.clone());
                    i += 1;
                }
            }
            "--bind" | "--connect" => {
                if let Some(val) = args.get(i + 1) {
                    addr = val.clone();
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    if serve {
        return server::run_server(&addr);
    }

    if ensure_server {
        drop(server::connect_or_spawn(&addr)?);
        return Ok(());
    }

    let mut client = server::connect_or_spawn(&addr)?;

    let caps = clipboard::query_terminal_capabilities();
    clipboard::set_clipboard_protocol(caps.clipboard);
    let kitty_clipboard = caps.clipboard == ClipboardProtocol::KittyOsc5522;
    let (cell_w, cell_h) = caps.cell_px.unwrap_or((0, 0));
    if (cell_w > 0 && cell_h > 0) || kitty_clipboard {
        let _ = client.send(&ClientMsg::SetPixelSize {
            cell_w,
            cell_h,
            kitty_clipboard,
        });
        let _ = client.recv::<ServerMsg>();
    }

    let mut hosts = Vec::new();
    client.send(&ClientMsg::ListHosts)?;
    if let ServerMsg::Hosts(saved_hosts) = client.recv::<ServerMsg>()? {
        hosts = saved_hosts;
    }
    if let Some(ssh_host) = ssh_host {
        client.send(&ClientMsg::AddHost { ssh_host })?;
        if let ServerMsg::Hosts(added) = client.recv::<ServerMsg>()? {
            for host in added {
                if !hosts.iter().any(|known| known.ssh_host == host.ssh_host) {
                    hosts.push(host);
                }
            }
        }
    }

    ratatui::run(|terminal| {
        // Without these sequences the terminal never reports mouse events, so
        // nothing could be forwarded to projections. The guard restores mouse
        // reporting on both normal and error/panic exits.
        execute!(
            io::stdout(),
            EnableMouseCapture,
            EnableBracketedPaste,
            PushKeyboardEnhancementFlags(
                KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                    | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                    | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES,
            ),
        )
        .map_err(io::Error::other)?;
        let _capture = MouseCaptureGuard;
        #[cfg(unix)]
        let _osc_stdin = clipboard::StdinOscFilterGuard::install();

        let size = terminal.size()?;
        let area = Rect::new(0, 0, size.width, size.height);
        let mut app = App::new(client, hosts, addr.clone(), area).map_err(io::Error::other)?;
        app.run(terminal)
    })?;

    Ok(())
}

/// Disables terminal mouse capture when dropped so that panics and early
/// returns leave the shell with normal mouse reporting restored.
struct MouseCaptureGuard;

impl Drop for MouseCaptureGuard {
    fn drop(&mut self) {
        let _ = execute!(
            io::stdout(),
            DisableMouseCapture,
            DisableBracketedPaste,
            PopKeyboardEnhancementFlags,
        );
        let _ = io::stdout().flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicking_tab_in_interacting_mode_switches_tab() {
        use std::net::{TcpListener, TcpStream};

        let make_snapshot = |active: usize, focused_id: usize, revision: u64| ScopeSnapshot {
            scope_id: 1,
            scope_name: "test".to_string(),
            revision,
            focused_id,
            passthrough: String::new(),
            root: SnapshotNode::Tabs {
                active,
                pages: vec![
                    crate::protocol::TabPageSnapshot {
                        id: 1,
                        name: "Tab1".to_string(),
                        cols: 78,
                        rows: 21,
                        state: Vec::new(),
                        scrollback: Vec::new(),
                        alternate_screen: false,
                        mouse_capture: false,
                    },
                    crate::protocol::TabPageSnapshot {
                        id: 2,
                        name: "Tab2".to_string(),
                        cols: 78,
                        rows: 21,
                        state: Vec::new(),
                        scrollback: Vec::new(),
                        alternate_screen: false,
                        mouse_capture: false,
                    },
                ],
            },
        };

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut enc = crate::crypto::EncryptedStream::handshake_server(stream).unwrap();
            while let Ok(msg) = enc.recv::<ClientMsg>() {
                match msg {
                    ClientMsg::CheckVersion { .. } => enc
                        .send(&ServerMsg::Version {
                            protocol: crate::protocol::PROTOCOL_VERSION,
                            version: env!("CARGO_PKG_VERSION").to_string(),
                        })
                        .unwrap(),
                    ClientMsg::ListScopes => enc.send(&ServerMsg::Scopes(Vec::new())).unwrap(),
                    ClientMsg::CreateScope { .. } => {
                        enc.send(&ServerMsg::Snapshot(make_snapshot(0, 1, 1)))
                            .unwrap();
                    }
                    ClientMsg::ActivateProjection {
                        scope_id: 1,
                        projection_id: 2,
                    } => {
                        enc.send(&ServerMsg::Snapshot(make_snapshot(1, 2, 2)))
                            .unwrap();
                    }
                    ClientMsg::Subscribe { .. } => {}
                    other => panic!("unexpected client message: {other:?}"),
                }
            }
        });

        let stream = TcpStream::connect(addr).unwrap();
        let conn = server::ClientConnection::from_stream(
            crate::crypto::EncryptedStream::handshake_client(stream).unwrap(),
            None,
            None,
        )
        .unwrap();
        let mut app =
            App::new(conn, Vec::new(), addr.to_string(), Rect::new(0, 0, 80, 24)).unwrap();
        app.set_mode(Mode::Interacting);

        // Tab1 ("  Tab1  ") occupies x=1..9 on row 0; Tab2 ("  Tab2  ") starts at x=9.
        app.handle_events(vec![Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 10,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })])
        .unwrap();

        assert_eq!(app.mode, Mode::Interacting);
        let snap = app.snapshot.as_ref().expect("snapshot should be present");
        assert_eq!(snap.focused_id, 2);
        match &snap.root {
            SnapshotNode::Tabs { active, .. } => assert_eq!(*active, 1),
            other => panic!("expected Tabs node, got {other:?}"),
        }

        drop(app);
        server.join().unwrap();
    }

    #[test]
    fn slice_contains_works() {
        let state = b"\x1b[?25h\x1b_Gi=1;OK\x1b\\\x1b[?1;2c";
        assert!(slice_contains(state, b"\x1b[?1;2c"), "da not found");
        assert!(slice_contains(state, b"\x1b_Gi=1;OK\x1b\\"), "ok not found");
        let root = SnapshotNode::Leaf {
            id: 1,
            name: String::new(),
            cols: 10,
            rows: 10,
            state: state.to_vec(),
            scrollback: Vec::new(),
            alternate_screen: false,
            mouse_capture: false,
        };
        assert!(
            root_has_raw_state(&root, &|s: &[u8]| slice_contains(s, b"\x1b[?1;2c")),
            "root da not found"
        );
    }

    #[test]
    fn repro_large_image_end_to_end() {
        use std::net::TcpStream;
        use std::time::Duration;

        let port = 7500 + (std::process::id() % 1000) as u16;
        let addr = format!("127.0.0.1:{port}");
        let script_path = std::env::temp_dir().join("harp_e2e_img.sh");
        let script = r#"#!/bin/bash
# Mimic icat's support detection: emit graphics capability probes (direct /
# file / shm query) plus a device-attributes query, then wait. The tty echoes
# the server's replies into the pane's screen, so the test can verify them.
python3 - <<'PY'
import sys
sys.stdout.buffer.write(b"\x1b_Ga=q,i=1,t=d,s=1,v=1,f=24,S=3;MTIz\x1b\\")
sys.stdout.buffer.write(b"\x1b_Ga=q,i=2,t=t,s=1,v=1,f=24,S=3;MTIz\x1b\\")
sys.stdout.buffer.write(b"\x1b_Ga=q,i=3,t=s,s=1,v=1,f=24,S=3;MTIz\x1b\\")
sys.stdout.buffer.write(b"\x1b[c")
sys.stdout.flush()
PY
sleep 30
echo E2E_DONE
"#;
        std::fs::write(&script_path, script).unwrap();
        let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(&script_path, perms).unwrap();

        let server_addr = addr.clone();
        std::thread::spawn(move || {
            let _ = crate::server::run_server(&server_addr);
        });
        // Wait for the server to accept.
        let mut stream = None;
        for _ in 0..50 {
            if let Ok(s) = TcpStream::connect(&addr) {
                stream = Some(s);
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let stream = stream.expect("server did not start");
        let mut client = crate::crypto::EncryptedStream::handshake_client(stream).unwrap();

        client
            .send(&ClientMsg::SetPixelSize {
                cell_w: 12,
                cell_h: 24,
                kitty_clipboard: false,
            })
            .unwrap();
        let _ = client.recv::<ServerMsg>();

        let cwd = std::env::temp_dir();
        client
            .send(&ClientMsg::CreateScope {
                cwd: cwd.clone(),
                cols: 80,
                rows: 24,
            })
            .unwrap();
        match client.recv::<ServerMsg>().unwrap() {
            ServerMsg::Snapshot(_) => {}
            other => panic!("expected snapshot on create, got {other:?}"),
        }

        // Split to run the image script in a fresh pane.
        client
            .send(&ClientMsg::Split {
                scope_id: 1,
                dir: NavDir::Left,
                spec: RemoteScopeSpec {
                    machine: "localhost".into(),
                    cwd: cwd.clone(),
                    program: script_path.display().to_string(),
                },
            })
            .unwrap();
        match client.recv::<ServerMsg>().unwrap() {
            ServerMsg::Snapshot(_) => {}
            other => panic!("expected snapshot on split, got {other:?}"),
        }

        // Poll until the probe responses reach the child's screen.
        let start = std::time::Instant::now();
        let mut total_passthrough = 0usize;
        let mut last_snap: Option<ScopeSnapshot> = None;
        loop {
            if start.elapsed() > Duration::from_secs(10) {
                let mut dumps = Vec::new();
                if let Some(snap) = &last_snap {
                    dump_leaf_states(&mut dumps, &snap.root);
                }
                panic!(
                    "TIMED OUT waiting for probe responses; passthrough={total_passthrough}; states={dumps:?}"
                );
            }
            client
                .send(&ClientMsg::Poll {
                    scope_id: 1,
                    last_revision: 0,
                })
                .unwrap();
            match client.recv::<ServerMsg>().unwrap() {
                ServerMsg::Snapshot(snap) => {
                    total_passthrough += snap.passthrough.len();
                    last_snap = Some(snap.clone());
                    let hit_verdict = root_has_leaf_state(&snap.root, &|text: &str| {
                        text.contains("Gi=1;OK") && text.contains("?1;2c")
                    });
                    if hit_verdict {
                        // The replies were echoed into the pane's screen, which
                        // proves they were delivered into the pty. Check that
                        // direct was OK'ed and file/shm rejected.
                        let ok_and_ebadf = root_has_leaf_state(&snap.root, &|text: &str| {
                            text.contains("Gi=1;OK")
                                && text.contains("Gi=2;EBADF")
                                && text.contains("Gi=3;EBADF")
                        });
                        eprintln!(
                            "completed at {:?} with {} passthrough bytes, ok={ok_and_ebadf}",
                            start.elapsed(),
                            total_passthrough
                        );
                        assert!(
                            ok_and_ebadf,
                            "server must answer direct OK and reject file/shm"
                        );
                        break;
                    }
                }
                ServerMsg::Unchanged => {}
                other => panic!("unexpected reply {other:?}"),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&script_path);
    }

    /// Whether any leaf in the snapshot tree satisfies `pred` over its visible
    /// screen text.
    fn root_has_leaf_state(root: &SnapshotNode, pred: &dyn Fn(&str) -> bool) -> bool {
        match root {
            SnapshotNode::Leaf { state, .. } => pred(&String::from_utf8_lossy(state)),
            SnapshotNode::Split { children, .. } => {
                children.iter().any(|c| root_has_leaf_state(&c.node, pred))
            }
            SnapshotNode::Tabs { pages, .. } => pages
                .iter()
                .any(|p| pred(&String::from_utf8_lossy(&p.state))),
        }
    }

    /// Collects the visible text of every leaf in the snapshot tree.
    fn dump_leaf_states(out: &mut Vec<String>, root: &SnapshotNode) {
        match root {
            SnapshotNode::Leaf { state, .. } => {
                out.push(String::from_utf8_lossy(state).into_owned());
            }
            SnapshotNode::Split { children, .. } => {
                for c in children {
                    dump_leaf_states(out, &c.node);
                }
            }
            SnapshotNode::Tabs { pages, .. } => {
                for p in pages {
                    out.push(String::from_utf8_lossy(&p.state).into_owned());
                }
            }
        }
    }

    /// Whether any leaf's raw screen bytes satisfy `pred`.
    fn root_has_raw_state(root: &SnapshotNode, pred: &dyn Fn(&[u8]) -> bool) -> bool {
        match root {
            SnapshotNode::Leaf { state, .. } => pred(state),
            SnapshotNode::Split { children, .. } => {
                children.iter().any(|c| root_has_raw_state(&c.node, pred))
            }
            SnapshotNode::Tabs { pages, .. } => pages.iter().any(|p| pred(&p.state)),
        }
    }

    fn slice_contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }
}
