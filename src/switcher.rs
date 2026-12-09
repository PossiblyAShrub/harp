use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    prelude::Buffer,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, List, ListItem, ListState, Paragraph, StatefulWidget, Widget},
};

use crate::keybinds::format_which_key_lines;
use crate::protocol::{HostInfo, ScopeInfo};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SwitcherAction {
    None,
    Cancel,
    Attach(u64),
    Rename(u64, String),
    CreateNew,
    CreateNewOn(String),
    AddHost,
    SaveLayout,
    LayoutError(String),
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct SwitcherLayout {
    folders: Vec<Folder>,
    order: Vec<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Folder {
    name: String,
    scopes: Vec<String>,
    #[serde(default)]
    collapsed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VisibleRow {
    TopLevelScope(usize),
    FolderHeader(usize),
    FolderScope(usize, usize),
    NewScope,
    NewScopeOnHost(usize),
    AddHost,
}

enum SwitcherMode {
    Browse,
    Search {
        query: String,
        selected: usize,
    },
    NewFolder {
        name: String,
    },
    Move {
        scopes: Vec<String>,
        target: usize,
        number_buf: String,
    },
}

const BROWSE_WHICH_KEY: &[(&str, &str)] = &[
    ("/", "search"),
    ("Space", "mark"),
    ("f", "new folder"),
    ("m", "move"),
    ("u", "unfile"),
    ("[/]", "reorder"),
    ("r", "rename"),
    ("d", "del folder"),
    ("h/l", "fold"),
    ("1.2", "jump"),
];
const MARKED_WHICH_KEY: &[(&str, &str)] = &[
    ("m", "move marked"),
    ("u", "to top level"),
    ("Space", "toggle"),
    ("Esc", "clear"),
];
const SEARCH_WHICH_KEY: &[(&str, &str)] = &[
    ("type", "filter"),
    ("↑/↓", "select"),
    ("Enter", "open"),
    ("Esc", "back"),
];
const MOVE_WHICH_KEY: &[(&str, &str)] = &[
    ("↑/↓", "choose"),
    ("0-9", "folder #"),
    ("Enter", "move"),
    ("Esc", "cancel"),
];
const FOLDER_WHICH_KEY: &[(&str, &str)] = &[("Enter", "create folder"), ("Esc", "cancel")];

fn scope_key(scope: &ScopeInfo) -> String {
    format!("{}:{}", scope.host, scope.id)
}

fn layout_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|p| p.join(".config/harp/switcher.json"))
}

pub struct ScopeSwitcher {
    scopes: Vec<ScopeInfo>,
    hosts: Vec<HostInfo>,
    selected: usize,
    allow_cancel: bool,
    layout: SwitcherLayout,
    mode: SwitcherMode,
    number_buffer: String,
    marked_scopes: HashSet<String>,
    layout_file: Option<PathBuf>,
    load_error: Option<String>,
}

impl ScopeSwitcher {
    pub fn new(scopes: Vec<ScopeInfo>, selected: usize, allow_cancel: bool) -> Self {
        Self::with_hosts(scopes, Vec::new(), selected, allow_cancel)
    }

    pub fn with_hosts(
        scopes: Vec<ScopeInfo>,
        hosts: Vec<HostInfo>,
        selected: usize,
        allow_cancel: bool,
    ) -> Self {
        let mut this = Self {
            scopes,
            hosts,
            selected,
            allow_cancel,
            layout: SwitcherLayout::default(),
            mode: SwitcherMode::Browse,
            number_buffer: String::new(),
            marked_scopes: HashSet::new(),
            layout_file: layout_path(),
            load_error: None,
        };
        this.load_layout();
        this.clamp_selected();
        this
    }

    pub fn load_layout(&mut self) {
        if let Some(path) = &self.layout_file {
            match std::fs::read(path) {
                Ok(data) => match serde_json::from_slice(&data) {
                    Ok(layout) => {
                        self.layout = layout;
                        self.dedup_folders();
                    }
                    Err(e) => self.load_error = Some(format!("Invalid switcher settings: {e}")),
                },
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    self.load_error = Some(format!("Could not read switcher settings: {e}"));
                }
                _ => {}
            }
        }
        self.sort_scopes();
    }

    fn dedup_folders(&mut self) {
        let mut seen = HashSet::new();
        for folder in &mut self.layout.folders {
            folder.scopes.retain(|key| seen.insert(key.clone()));
        }
    }

    fn sort_scopes(&mut self) {
        let mut positions = HashMap::new();
        for (idx, key) in self.layout.order.iter().enumerate() {
            positions.entry(key.as_str()).or_insert(idx);
        }
        self.scopes
            .sort_by_key(|s| positions.get(scope_key(s).as_str()).copied().unwrap_or(usize::MAX));
    }

    fn save_layout(&mut self) -> Result<(), String> {
        let Some(path) = &self.layout_file else {
            return Ok(());
        };
        let parent = path.parent().ok_or("Invalid switcher layout path")?;
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Could not create switcher settings directory: {e}"))?;
        let tmp = parent.join(format!("switcher.{}.tmp", std::process::id()));
        let data = serde_json::to_vec_pretty(&self.layout).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, data).map_err(|e| format!("Could not write settings: {e}"))?;
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(tmp);
            return Err(format!("Could not save settings: {e}"));
        }
        self.load_error = None;
        Ok(())
    }

    fn save_action(&mut self) -> SwitcherAction {
        match self.save_layout() {
            Ok(()) => SwitcherAction::SaveLayout,
            Err(e) => SwitcherAction::LayoutError(e),
        }
    }

    fn folder_index_for(&self, scope: &ScopeInfo) -> Option<usize> {
        let key = scope_key(scope);
        self.layout.folders.iter().position(|f| f.scopes.contains(&key))
    }

    fn folder_scope_entries(&self, folder_idx: usize) -> Vec<(usize, &ScopeInfo)> {
        let Some(folder) = self.layout.folders.get(folder_idx) else {
            return Vec::new();
        };
        folder
            .scopes
            .iter()
            .filter_map(|key| {
                self.scopes
                    .iter()
                    .enumerate()
                    .find(|(_, s)| scope_key(s) == *key)
            })
            .filter(|(_, s)| self.folder_index_for(s) == Some(folder_idx))
            .collect()
    }

    fn top_level_scope(&self, number: usize) -> Option<&ScopeInfo> {
        self.scopes
            .iter()
            .filter(|s| self.folder_index_for(s).is_none())
            .nth(number.checked_sub(1)?)
    }

    fn visible_rows(&self) -> Vec<VisibleRow> {
        let mut rows = Vec::new();
        for (idx, scope) in self.scopes.iter().enumerate() {
            if self.folder_index_for(scope).is_none() {
                rows.push(VisibleRow::TopLevelScope(idx));
            }
        }
        for (fi, folder) in self.layout.folders.iter().enumerate() {
            rows.push(VisibleRow::FolderHeader(fi));
            if !folder.collapsed {
                for (si, _) in self.folder_scope_entries(fi) {
                    rows.push(VisibleRow::FolderScope(fi, si));
                }
            }
        }
        rows.push(VisibleRow::NewScope);
        rows.extend((0..self.hosts.len()).map(VisibleRow::NewScopeOnHost));
        rows.push(VisibleRow::AddHost);
        rows
    }

    fn clamp_selected(&mut self) {
        let count = self.visible_rows().len();
        self.selected = self.selected.min(count.saturating_sub(1));
    }

    fn selected_row(&self) -> Option<VisibleRow> {
        self.visible_rows().get(self.selected).copied()
    }

    fn selected_scope_index(&self) -> Option<usize> {
        match self.selected_row()? {
            VisibleRow::TopLevelScope(i) | VisibleRow::FolderScope(_, i) => Some(i),
            _ => None,
        }
    }

    pub fn update_scope_name(&mut self, scope_id: u64, name: String) {
        if let Some(scope) = self.scopes.iter_mut().find(|s| s.id == scope_id) {
            scope.name = name;
        }
    }

    pub fn select_scope(&mut self, scope_id: u64) {
        let idx = self
            .scopes
            .iter()
            .position(|s| s.id == scope_id && s.host.is_empty())
            .or_else(|| self.scopes.iter().position(|s| s.id == scope_id));
        let Some(idx) = idx else { return };
        if let Some(fi) = self.folder_index_for(&self.scopes[idx]) {
            self.layout.folders[fi].collapsed = false;
        }
        self.select_scope_by_key(&scope_key(&self.scopes[idx]));
    }

    fn select_scope_by_key(&mut self, key: &str) {
        if let Some(pos) = self.visible_rows().iter().position(|row| match *row {
            VisibleRow::TopLevelScope(i) | VisibleRow::FolderScope(_, i) => {
                scope_key(&self.scopes[i]) == key
            }
            _ => false,
        }) {
            self.selected = pos;
        }
    }

    fn persist_scope_order(&mut self) -> Result<(), String> {
        let mut order: Vec<String> = self.scopes.iter().map(scope_key).collect();
        let visible: HashSet<String> = order.iter().cloned().collect();
        order.extend(
            self.layout
                .order
                .iter()
                .filter(|k| !visible.contains(k.as_str()))
                .cloned(),
        );
        self.layout.order = order;
        self.save_layout()
    }

    fn search_matches(&self, query: &str) -> Vec<usize> {
        let mut scored: Vec<(usize, i32)> = self
            .scopes
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| {
                if query.is_empty() {
                    return Some((idx, 0));
                }
                let folder = self
                    .folder_index_for(s)
                    .map_or("", |fi| self.layout.folders[fi].name.as_str());
                let hay = format!("{} {} {} {}", s.name, folder, s.host, s.cwd.display());
                fuzzy_score(query, &hay).map(|score| (idx, score))
            })
            .collect();
        if !query.is_empty() {
            scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        }
        scored.into_iter().map(|(i, _)| i).collect()
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SwitcherAction {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return SwitcherAction::None;
        }
        match &self.mode {
            SwitcherMode::Move { .. } => self.handle_move_key(key),
            SwitcherMode::NewFolder { .. } => self.handle_folder_prompt_key(key),
            SwitcherMode::Search { .. } => self.handle_search_key(key),
            SwitcherMode::Browse => self.handle_browse_key(key),
        }
    }

    fn handle_move_key(&mut self, key: KeyEvent) -> SwitcherAction {
        let folders_len = self.layout.folders.len();
        let SwitcherMode::Move {
            target,
            number_buf,
            ..
        } = &mut self.mode
        else {
            return SwitcherAction::None;
        };

        if let Some(delta) = nav_delta(key, true) {
            number_buf.clear();
            *target = step_index(*target, delta, folders_len + 1);
            return SwitcherAction::None;
        }

        match key.code {
            KeyCode::Esc => self.mode = SwitcherMode::Browse,
            KeyCode::Backspace => {
                number_buf.pop();
                if let Ok(n) = number_buf.parse::<usize>()
                    && n <= folders_len
                {
                    *target = n;
                }
            }
            KeyCode::Char(ch)
                if ch.is_ascii_digit() && key.modifiers == KeyModifiers::NONE =>
            {
                number_buf.push(ch);
                if let Ok(n) = number_buf.parse::<usize>()
                    && n <= folders_len
                {
                    *target = n;
                }
            }
            KeyCode::Enter => {
                let buf = std::mem::take(number_buf);
                let dest = if buf.is_empty() {
                    *target
                } else if let Ok(n) = buf.parse::<usize>()
                    && n <= folders_len
                {
                    n
                } else {
                    return SwitcherAction::None;
                };
                let SwitcherMode::Move { scopes, .. } =
                    std::mem::replace(&mut self.mode, SwitcherMode::Browse)
                else {
                    return SwitcherAction::None;
                };
                return self.apply_move(scopes, dest);
            }
            _ => {}
        }
        SwitcherAction::None
    }

    fn apply_move(&mut self, keys: Vec<String>, dest: usize) -> SwitcherAction {
        let anchor = keys.first().cloned();
        let moving_set: HashSet<&str> = keys.iter().map(String::as_str).collect();
        for folder in &mut self.layout.folders {
            folder.scopes.retain(|k| !moving_set.contains(k.as_str()));
        }
        if let Some(fi) = dest.checked_sub(1)
            && let Some(folder) = self.layout.folders.get_mut(fi)
        {
            folder.collapsed = false;
            folder.scopes.extend(keys);
        }
        self.marked_scopes.clear();
        if let Some(key) = anchor {
            self.select_scope_by_key(&key);
        }
        self.clamp_selected();
        self.save_action()
    }

    fn handle_folder_prompt_key(&mut self, key: KeyEvent) -> SwitcherAction {
        let SwitcherMode::NewFolder { name } = &mut self.mode else {
            return SwitcherAction::None;
        };
        match key.code {
            KeyCode::Esc => self.mode = SwitcherMode::Browse,
            KeyCode::Backspace => {
                name.pop();
            }
            KeyCode::Char(ch)
                if !ch.is_control() && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                name.push(ch);
            }
            KeyCode::Enter => {
                let trimmed = name.trim().to_string();
                self.mode = SwitcherMode::Browse;
                if !trimmed.is_empty() {
                    self.layout.folders.push(Folder {
                        name: trimmed,
                        scopes: Vec::new(),
                        collapsed: false,
                    });
                    let fi = self.layout.folders.len() - 1;
                    if let Some(pos) = self
                        .visible_rows()
                        .iter()
                        .position(|r| *r == VisibleRow::FolderHeader(fi))
                    {
                        self.selected = pos;
                    }
                    return self.save_action();
                }
            }
            _ => {}
        }
        SwitcherAction::None
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> SwitcherAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let (query_str, sel) = match &self.mode {
            SwitcherMode::Search { query, selected } => (query.clone(), *selected),
            _ => return SwitcherAction::None,
        };
        let matches = self.search_matches(&query_str);

        if let Some(delta) = nav_delta(key, false) {
            if let SwitcherMode::Search { selected, .. } = &mut self.mode {
                *selected = step_index(sel, delta, matches.len());
            }
            return SwitcherAction::None;
        }

        match key.code {
            KeyCode::Esc => self.mode = SwitcherMode::Browse,
            KeyCode::Enter => {
                if let Some(&scope_idx) = matches.get(sel) {
                    let id = self.scopes[scope_idx].id;
                    self.mode = SwitcherMode::Browse;
                    return SwitcherAction::Attach(id);
                }
            }
            KeyCode::Backspace => {
                if let SwitcherMode::Search { query, selected } = &mut self.mode {
                    query.pop();
                    *selected = 0;
                }
            }
            KeyCode::Char(ch) if !ch.is_control() && !ctrl => {
                if let SwitcherMode::Search { query, selected } = &mut self.mode {
                    query.push(ch);
                    *selected = 0;
                }
            }
            _ => {}
        }
        SwitcherAction::None
    }

    fn handle_browse_key(&mut self, key: KeyEvent) -> SwitcherAction {
        if !self.number_buffer.is_empty() {
            if key.code == KeyCode::Backspace {
                self.number_buffer.pop();
                return SwitcherAction::None;
            }
            let keeps = matches!(
                key.code,
                KeyCode::Char(ch) if (ch.is_ascii_digit() || ch == '.')
                    && key.modifiers == KeyModifiers::NONE
            ) || matches!(key.code, KeyCode::Enter | KeyCode::Esc);
            if !keeps {
                self.number_buffer.clear();
            }
        }

        let none = key.modifiers == KeyModifiers::NONE;
        let row_count = self.visible_rows().len();

        if key.modifiers.contains(KeyModifiers::SHIFT) {
            match key.code {
                KeyCode::Up => return self.reorder_selected(-1),
                KeyCode::Down => return self.reorder_selected(1),
                _ => {}
            }
        }
        if let Some(delta) = nav_delta(key, true) {
            self.selected = step_index(self.selected, delta, row_count);
            return SwitcherAction::None;
        }

        match key.code {
            KeyCode::Esc if !self.number_buffer.is_empty() => self.number_buffer.clear(),
            KeyCode::Esc if !self.marked_scopes.is_empty() => self.marked_scopes.clear(),
            KeyCode::Esc => return SwitcherAction::Cancel,
            KeyCode::Home => self.selected = 0,
            KeyCode::Char('g') if none => self.selected = 0,
            KeyCode::End => self.selected = row_count.saturating_sub(1),
            KeyCode::Char('G') => self.selected = row_count.saturating_sub(1),
            KeyCode::Left => return self.fold_or_parent(true),
            KeyCode::Char('h') if none => return self.fold_or_parent(true),
            KeyCode::Right => return self.fold_or_parent(false),
            KeyCode::Char('l') if none => return self.fold_or_parent(false),
            KeyCode::Char('/') if none => {
                self.mode = SwitcherMode::Search {
                    query: String::new(),
                    selected: 0,
                };
            }
            KeyCode::Char(' ') if none => {
                if let Some(idx) = self.selected_scope_index() {
                    let k = scope_key(&self.scopes[idx]);
                    if !self.marked_scopes.remove(&k) {
                        self.marked_scopes.insert(k);
                    }
                    self.selected = step_index(self.selected, 1, row_count);
                }
            }
            KeyCode::Char('r') if none => {
                if let Some(idx) = self.selected_scope_index() {
                    let s = &self.scopes[idx];
                    return SwitcherAction::Rename(s.id, s.name.clone());
                }
            }
            KeyCode::Enter => {
                if !self.number_buffer.is_empty() {
                    let entry = std::mem::take(&mut self.number_buffer);
                    return self
                        .resolve_number_target(&entry)
                        .map_or(SwitcherAction::None, SwitcherAction::Attach);
                }
                return self.activate_selected();
            }
            KeyCode::Char('f') if none => {
                self.mode = SwitcherMode::NewFolder {
                    name: String::new(),
                };
            }
            KeyCode::Char('d') | KeyCode::Delete if none => {
                if let Some(VisibleRow::FolderHeader(fi)) = self.selected_row() {
                    self.layout.folders.remove(fi);
                    self.clamp_selected();
                    return self.save_action();
                }
            }
            KeyCode::Char('m') if none => self.begin_move(),
            KeyCode::Char('u') if none => return self.unfile_targets(),
            KeyCode::Char(ch) if (ch.is_ascii_digit() || ch == '.') && none => {
                self.number_buffer.push(ch);
            }
            KeyCode::Char('[') | KeyCode::Char('K') => return self.reorder_selected(-1),
            KeyCode::Char(']') | KeyCode::Char('J') => return self.reorder_selected(1),
            _ => {}
        }
        SwitcherAction::None
    }

    fn fold_or_parent(&mut self, left: bool) -> SwitcherAction {
        match (left, self.selected_row()) {
            (true, Some(VisibleRow::FolderHeader(fi))) if !self.layout.folders[fi].collapsed => {
                self.layout.folders[fi].collapsed = true;
                self.save_action()
            }
            (true, Some(VisibleRow::FolderScope(fi, _))) => {
                if let Some(pos) = self
                    .visible_rows()
                    .iter()
                    .position(|r| *r == VisibleRow::FolderHeader(fi))
                {
                    self.selected = pos;
                }
                SwitcherAction::None
            }
            (false, Some(VisibleRow::FolderHeader(fi))) if self.layout.folders[fi].collapsed => {
                self.layout.folders[fi].collapsed = false;
                self.save_action()
            }
            (false, Some(VisibleRow::FolderHeader(fi)))
                if matches!(
                    self.visible_rows().get(self.selected + 1),
                    Some(VisibleRow::FolderScope(next_fi, _)) if *next_fi == fi
                ) =>
            {
                self.selected += 1;
                SwitcherAction::None
            }
            _ => SwitcherAction::None,
        }
    }

    fn begin_move(&mut self) {
        let scopes: Vec<String> = if !self.marked_scopes.is_empty() {
            self.scopes
                .iter()
                .map(scope_key)
                .filter(|k| self.marked_scopes.contains(k))
                .collect()
        } else if let Some(idx) = self.selected_scope_index() {
            vec![scope_key(&self.scopes[idx])]
        } else {
            return;
        };
        let target = if scopes.len() == 1 {
            self.scopes
                .iter()
                .find(|s| scope_key(s) == scopes[0])
                .and_then(|s| self.folder_index_for(s))
                .map_or(0, |i| i + 1)
        } else {
            0
        };
        self.mode = SwitcherMode::Move {
            scopes,
            target,
            number_buf: String::new(),
        };
    }

    fn unfile_targets(&mut self) -> SwitcherAction {
        let keys: Vec<String> = if !self.marked_scopes.is_empty() {
            self.scopes
                .iter()
                .map(scope_key)
                .filter(|k| self.marked_scopes.contains(k))
                .collect()
        } else if let Some(idx) = self.selected_scope_index() {
            vec![scope_key(&self.scopes[idx])]
        } else {
            return SwitcherAction::None;
        };
        self.apply_move(keys, 0)
    }

    fn resolve_number_target(&self, entry: &str) -> Option<u64> {
        let scope = if let Some((folder, item)) = entry.split_once('.') {
            let fi = folder.parse::<usize>().ok()?.checked_sub(1)?;
            let ii = item.parse::<usize>().ok()?.checked_sub(1)?;
            self.folder_scope_entries(fi).get(ii).map(|(_, s)| *s)?
        } else {
            self.top_level_scope(entry.parse::<usize>().ok()?)?
        };
        Some(scope.id)
    }

    fn activate_selected(&mut self) -> SwitcherAction {
        match self.selected_row() {
            Some(VisibleRow::TopLevelScope(i) | VisibleRow::FolderScope(_, i)) => {
                SwitcherAction::Attach(self.scopes[i].id)
            }
            Some(VisibleRow::FolderHeader(fi)) => {
                self.layout.folders[fi].collapsed = !self.layout.folders[fi].collapsed;
                self.save_action()
            }
            Some(VisibleRow::NewScope) => SwitcherAction::CreateNew,
            Some(VisibleRow::NewScopeOnHost(hi)) => {
                SwitcherAction::CreateNewOn(self.hosts[hi].ssh_host.clone())
            }
            Some(VisibleRow::AddHost) | None => SwitcherAction::AddHost,
        }
    }

    fn reorder_selected(&mut self, delta: isize) -> SwitcherAction {
        match self.selected_row() {
            Some(VisibleRow::TopLevelScope(scope_idx)) => {
                let top: Vec<usize> = self
                    .scopes
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| self.folder_index_for(s).is_none())
                    .map(|(i, _)| i)
                    .collect();
                if let Some(pos) = top.iter().position(|&i| i == scope_idx)
                    && let Some(&other) = pos.checked_add_signed(delta).and_then(|p| top.get(p))
                {
                    let key = scope_key(&self.scopes[scope_idx]);
                    self.scopes.swap(scope_idx, other);
                    self.select_scope_by_key(&key);
                }
                match self.persist_scope_order() {
                    Ok(()) => SwitcherAction::SaveLayout,
                    Err(e) => SwitcherAction::LayoutError(e),
                }
            }
            Some(VisibleRow::FolderScope(fi, scope_idx)) => {
                let key = scope_key(&self.scopes[scope_idx]);
                let visible: Vec<String> = self
                    .folder_scope_entries(fi)
                    .into_iter()
                    .map(|(_, s)| scope_key(s))
                    .collect();
                if let Some(pos) = visible.iter().position(|k| k == &key)
                    && let Some(other) = pos.checked_add_signed(delta).and_then(|p| visible.get(p))
                {
                    let list = &mut self.layout.folders[fi].scopes;
                    if let (Some(a), Some(b)) = (
                        list.iter().position(|k| k == &key),
                        list.iter().position(|k| k == other),
                    ) {
                        list.swap(a, b);
                    }
                    self.select_scope_by_key(&key);
                }
                self.save_action()
            }
            Some(VisibleRow::FolderHeader(fi)) => {
                if let Some(target) = fi.checked_add_signed(delta)
                    && target < self.layout.folders.len()
                {
                    self.layout.folders.swap(fi, target);
                    if let Some(pos) = self
                        .visible_rows()
                        .iter()
                        .position(|r| *r == VisibleRow::FolderHeader(target))
                    {
                        self.selected = pos;
                    }
                }
                self.save_action()
            }
            _ => SwitcherAction::None,
        }
    }

    fn format_scope_label(&self, scope: &ScopeInfo, prefix: &str) -> String {
        let mark = if self.marked_scopes.contains(&scope_key(scope)) {
            "[x] "
        } else {
            ""
        };
        let host = if scope.host.is_empty() {
            String::new()
        } else {
            format!(" @{}", scope.host)
        };
        format!(
            "{mark}#{} {prefix}{} ({} panes){host} [{}]",
            scope.id & 0x0000_FFFF_FFFF_FFFF,
            scope.name,
            scope.pane_count,
            scope.cwd.display()
        )
    }

    fn which_key_items(&self) -> Vec<(String, String, bool)> {
        let raw = match &self.mode {
            SwitcherMode::NewFolder { .. } => FOLDER_WHICH_KEY,
            SwitcherMode::Search { .. } => SEARCH_WHICH_KEY,
            SwitcherMode::Move { .. } => MOVE_WHICH_KEY,
            SwitcherMode::Browse if !self.marked_scopes.is_empty() => MARKED_WHICH_KEY,
            SwitcherMode::Browse => BROWSE_WHICH_KEY,
        };
        raw.iter()
            .map(|&(k, l)| (k.to_string(), l.to_string(), false))
            .collect()
    }

    fn popup_title(&self) -> String {
        match &self.mode {
            SwitcherMode::NewFolder { .. } => " New Scope Folder ".to_string(),
            SwitcherMode::Search { .. } => " Find Scope ".to_string(),
            SwitcherMode::Move {
                scopes,
                number_buf,
                ..
            } => {
                let base = if scopes.len() > 1 {
                    "Move Scopes"
                } else {
                    "Move Scope"
                };
                if number_buf.is_empty() {
                    format!(" {base} ")
                } else {
                    format!(" {base} (dest: {number_buf}) ")
                }
            }
            SwitcherMode::Browse => {
                if !self.number_buffer.is_empty() {
                    format!(" Switch Scope (#{}) ", self.number_buffer)
                } else if !self.marked_scopes.is_empty() {
                    format!(" Switch Scope ({} marked) ", self.marked_scopes.len())
                } else if let Some(err) = &self.load_error {
                    format!(" Switch Scope ({err}) ")
                } else if self.allow_cancel {
                    " Switch Scope ".to_string()
                } else {
                    " Resume or Create Scope ".to_string()
                }
            }
        }
    }

    fn render_list(&self, area: Rect, buf: &mut Buffer) {
        match &self.mode {
            SwitcherMode::NewFolder { name } => {
                let chunks = Layout::new(
                    Direction::Vertical,
                    [Constraint::Length(3), Constraint::Min(0)],
                )
                .split(area);
                let block = Block::bordered()
                    .title(" Folder Name ")
                    .border_style(Style::default().fg(Color::Yellow));
                let inner = block.inner(chunks[0]);
                block.render(chunks[0], buf);
                Paragraph::new(Line::from(vec![
                    Span::raw(name.as_str()),
                    Span::styled(" ", Style::default().fg(Color::Black).bg(Color::White)),
                ]))
                .render(inner, buf);
            }
            SwitcherMode::Search { query, selected } => {
                let matches = self.search_matches(query);
                let chunks = Layout::new(
                    Direction::Vertical,
                    [Constraint::Length(3), Constraint::Min(1)],
                )
                .split(area);
                let block = Block::bordered()
                    .title(format!(" Search ({}/{}) ", matches.len(), self.scopes.len()))
                    .border_style(Style::default().fg(Color::Cyan));
                let inner = block.inner(chunks[0]);
                block.render(chunks[0], buf);
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        "/ ",
                        Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(query.as_str()),
                    Span::styled(" ", Style::default().fg(Color::Black).bg(Color::White)),
                ]))
                .render(inner, buf);

                if matches.is_empty() {
                    Paragraph::new(Span::styled(
                        "  No matching scopes",
                        Style::default().fg(Color::DarkGray),
                    ))
                    .render(chunks[1], buf);
                    return;
                }
                let items: Vec<ListItem> = matches
                    .iter()
                    .enumerate()
                    .map(|(ri, &si)| {
                        let s = &self.scopes[si];
                        let prefix = self
                            .folder_index_for(s)
                            .map_or_else(String::new, |fi| {
                                format!("{}/", self.layout.folders[fi].name)
                            });
                        styled_list_item(
                            self.format_scope_label(s, &prefix),
                            ri == *selected,
                            Color::Reset,
                            Color::Cyan,
                        )
                    })
                    .collect();
                render_stateful_list(items, *selected, chunks[1], buf);
            }
            SwitcherMode::Move { target, .. } => {
                let top_count = self
                    .scopes
                    .iter()
                    .filter(|s| self.folder_index_for(s).is_none())
                    .count();
                let items: Vec<ListItem> = std::iter::once("Top level")
                    .chain(self.layout.folders.iter().map(|f| f.name.as_str()))
                    .enumerate()
                    .map(|(n, name)| {
                        let count = if n == 0 {
                            top_count
                        } else {
                            self.folder_scope_entries(n - 1).len()
                        };
                        let unit = if count == 1 { "scope" } else { "scopes" };
                        styled_list_item(
                            format!("{n} {name} ({count} {unit})"),
                            n == *target,
                            Color::Reset,
                            Color::Cyan,
                        )
                    })
                    .collect();
                render_stateful_list(items, *target, area, buf);
            }
            SwitcherMode::Browse => {
                let mut root_num = 0usize;
                let mut folder_nums: HashMap<usize, usize> = HashMap::new();
                let items: Vec<ListItem> = self
                    .visible_rows()
                    .iter()
                    .enumerate()
                    .map(|(ri, row)| {
                        let sel = ri == self.selected;
                        match *row {
                            VisibleRow::TopLevelScope(si) => {
                                root_num += 1;
                                let s = &self.scopes[si];
                                let fg = if self.marked_scopes.contains(&scope_key(s)) {
                                    Color::Yellow
                                } else {
                                    Color::Reset
                                };
                                styled_list_item(
                                    self.format_scope_label(s, &format!("{root_num}: ")),
                                    sel,
                                    fg,
                                    Color::Cyan,
                                )
                            }
                            VisibleRow::FolderHeader(fi) => {
                                let f = &self.layout.folders[fi];
                                let icon = if f.collapsed { "▶" } else { "▼" };
                                let count = self.folder_scope_entries(fi).len();
                                let unit = if count == 1 { "scope" } else { "scopes" };
                                styled_list_item(
                                    format!("{icon} {}. {}/ ({count} {unit})", fi + 1, f.name),
                                    sel,
                                    Color::Yellow,
                                    Color::Cyan,
                                )
                            }
                            VisibleRow::FolderScope(fi, si) => {
                                let n = folder_nums
                                    .entry(fi)
                                    .and_modify(|x| *x += 1)
                                    .or_insert(1);
                                let s = &self.scopes[si];
                                let fg = if self.marked_scopes.contains(&scope_key(s)) {
                                    Color::Yellow
                                } else {
                                    Color::Reset
                                };
                                styled_list_item(
                                    format!(
                                        "  {}",
                                        self.format_scope_label(s, &format!("{}.{n} ", fi + 1))
                                    ),
                                    sel,
                                    fg,
                                    Color::Cyan,
                                )
                            }
                            VisibleRow::NewScope => styled_list_item(
                                "+ New Scope".to_string(),
                                sel,
                                Color::Green,
                                Color::Green,
                            ),
                            VisibleRow::NewScopeOnHost(hi) => styled_list_item(
                                format!("+ New Scope on {}", self.hosts[hi].name),
                                sel,
                                Color::Green,
                                Color::Green,
                            ),
                            VisibleRow::AddHost => styled_list_item(
                                "+ Add SSH Host".to_string(),
                                sel,
                                Color::Cyan,
                                Color::Cyan,
                            ),
                        }
                    })
                    .collect();
                render_stateful_list(items, self.selected, area, buf);
            }
        }
    }
}

impl Widget for &ScopeSwitcher {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let popup_width = match &self.mode {
            SwitcherMode::NewFolder { .. } => area.width.saturating_sub(4).clamp(28, 56),
            _ => area.width.saturating_sub(4).clamp(28, 76),
        };
        let which_key_lines =
            format_which_key_lines(&self.which_key_items(), popup_width.saturating_sub(2));
        let wk_height = which_key_lines.len() as u16;

        let body_rows = match &self.mode {
            SwitcherMode::NewFolder { .. } => 3,
            SwitcherMode::Move { .. } => self.layout.folders.len() + 1,
            SwitcherMode::Search { query, .. } => self.search_matches(query).len().max(1) + 3,
            SwitcherMode::Browse => self.visible_rows().len(),
        };
        let desired_height = body_rows.max(1) as u16 + 2 + wk_height;
        let popup_height = area.height.saturating_sub(2).min(desired_height).max(7);
        let popup = centered_popup(area, popup_width, popup_height);

        Clear.render(popup, buf);
        let outer = Block::bordered().title(self.popup_title());
        let inner = outer.inner(popup);
        outer.render(popup, buf);

        let chunks = Layout::new(
            Direction::Vertical,
            [Constraint::Min(3), Constraint::Length(wk_height)],
        )
        .split(inner);

        self.render_list(chunks[0], buf);
        Paragraph::new(which_key_lines).render(chunks[1], buf);
    }
}

fn nav_delta(key: KeyEvent, allow_plain_jk: bool) -> Option<isize> {
    let none = key.modifiers == KeyModifiers::NONE;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Up if none => Some(-1),
        KeyCode::Down if none => Some(1),
        KeyCode::Char('k') if allow_plain_jk && none => Some(-1),
        KeyCode::Char('j') if allow_plain_jk && none => Some(1),
        KeyCode::Char('p' | 'k') if ctrl => Some(-1),
        KeyCode::Char('n' | 'j') if ctrl => Some(1),
        _ => None,
    }
}

fn step_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        0
    } else {
        current.saturating_add_signed(delta).min(len - 1)
    }
}

fn render_stateful_list(items: Vec<ListItem>, selected: usize, area: Rect, buf: &mut Buffer) {
    let mut state = ListState::default();
    state.select(Some(selected));
    StatefulWidget::render(List::new(items), area, buf, &mut state);
}

/// Telescope-style case-insensitive subsequence fuzzy scorer.
fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q.is_empty() {
        return Some(0);
    }
    let c: Vec<char> = candidate.chars().flat_map(char::to_lowercase).collect();
    let (mut score, mut qi, mut prev): (i32, usize, Option<usize>) = (0, 0, None);

    for (ci, &ch) in c.iter().enumerate() {
        if qi < q.len() && ch == q[qi] {
            score += 10;
            if ci == 0 || matches!(c[ci - 1], '/' | '-' | '_' | ' ' | '.' | ':') {
                score += 8;
            }
            score += match prev {
                Some(p) if ci == p + 1 => 12,
                Some(p) => -((ci - p - 1).min(10) as i32),
                None => -(ci.min(15) as i32),
            };
            prev = Some(ci);
            qi += 1;
        }
    }
    (qi == q.len()).then_some(score)
}

fn styled_list_item(
    label: String,
    selected: bool,
    fg: Color,
    selected_bg: Color,
) -> ListItem<'static> {
    let prefix = if selected { "> " } else { "  " };
    let style = if selected {
        Style::default()
            .fg(Color::Black)
            .bg(selected_bg)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(fg)
    };
    ListItem::new(Line::from(Span::styled(format!("{prefix}{label}"), style)))
}

fn centered_popup(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RenameAction {
    None,
    Cancel,
    Confirm(String),
}

pub struct RenameModal {
    name: String,
    cursor: usize,
}

impl RenameModal {
    pub fn new(current_name: impl Into<String>) -> Self {
        let name = current_name.into();
        let cursor = name.chars().count();
        Self { name, cursor }
    }

    pub fn handle_key(&mut self, key_event: KeyEvent) -> RenameAction {
        if !matches!(key_event.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return RenameAction::None;
        }
        match key_event.code {
            KeyCode::Esc => return RenameAction::Cancel,
            KeyCode::Enter => {
                let trimmed = self.name.trim();
                return if trimmed.is_empty() {
                    RenameAction::Cancel
                } else {
                    RenameAction::Confirm(trimmed.to_string())
                };
            }
            KeyCode::Char(c)
                if !c.is_control() && !key_event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                let idx = char_to_byte_index(&self.name, self.cursor);
                self.name.insert(idx, c);
                self.cursor += 1;
            }
            KeyCode::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                let idx = char_to_byte_index(&self.name, self.cursor);
                self.name.remove(idx);
            }
            KeyCode::Delete if self.cursor < self.name.chars().count() => {
                let idx = char_to_byte_index(&self.name, self.cursor);
                self.name.remove(idx);
            }
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right if self.cursor < self.name.chars().count() => self.cursor += 1,
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.name.chars().count(),
            _ => {}
        }
        RenameAction::None
    }
}

impl Widget for &RenameModal {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let popup_width = area.width.saturating_sub(4).clamp(24, 52);
        let popup_height = 6u16.min(area.height.saturating_sub(2)).max(5);
        let popup = centered_popup(area, popup_width, popup_height);

        Clear.render(popup, buf);
        let outer = Block::bordered().title(" Rename Scope ");
        let inner = outer.inner(popup);
        outer.render(popup, buf);

        let chunks = Layout::new(
            Direction::Vertical,
            [Constraint::Length(3), Constraint::Length(1)],
        )
        .split(inner);

        let input_block = Block::bordered().border_style(Style::default().fg(Color::Yellow));
        let input_inner = input_block.inner(chunks[0]);
        input_block.render(chunks[0], buf);

        let byte_idx = char_to_byte_index(&self.name, self.cursor);
        let before = &self.name[..byte_idx];
        let (cursor_ch, after) = if byte_idx < self.name.len() {
            let ch = self.name[byte_idx..].chars().next().unwrap();
            (ch.to_string(), &self.name[byte_idx + ch.len_utf8()..])
        } else {
            (" ".to_string(), "")
        };
        Paragraph::new(Line::from(vec![
            Span::raw(before),
            Span::styled(
                cursor_ch,
                Style::default().fg(Color::Black).bg(Color::White),
            ),
            Span::raw(after),
        ]))
        .render(input_inner, buf);

        Paragraph::new(Span::styled(
            "Enter: save | Esc: cancel",
            Style::default().fg(Color::DarkGray),
        ))
        .render(chunks[1], buf);
    }
}

fn char_to_byte_index(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(idx, _)| idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn scope(id: u64, host: &str) -> ScopeInfo {
        ScopeInfo {
            id,
            name: format!("scope-{id}"),
            cwd: PathBuf::from("/tmp"),
            pane_count: 1,
            host: host.to_string(),
        }
    }

    fn test_switcher(scopes: Vec<ScopeInfo>) -> ScopeSwitcher {
        let mut switcher = ScopeSwitcher::new(scopes, 0, true);
        switcher.layout_file = None;
        switcher.layout = SwitcherLayout::default();
        switcher.load_error = None;
        switcher
    }

    fn render_text(switcher: &ScopeSwitcher, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buffer = Buffer::empty(area);
        switcher.render(area, &mut buffer);
        (0..area.height)
            .map(|row| {
                (0..area.width)
                    .map(|column| buffer[(column, row)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn switcher_selects_existing_or_new_scope() {
        let mut switcher = test_switcher(vec![scope(7, "")]);
        switcher.scopes[0].name = "harp".to_string();
        switcher.scopes[0].cwd = PathBuf::from("/tmp/harp");
        switcher.scopes[0].pane_count = 2;
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('r'))),
            SwitcherAction::Rename(7, "harp".to_string())
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(7)
        );
        switcher.handle_key(key(KeyCode::Down));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('r'))),
            SwitcherAction::None
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::CreateNew
        );
        switcher.update_scope_name(7, "backend".to_string());
        switcher.handle_key(key(KeyCode::Up));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('r'))),
            SwitcherAction::Rename(7, "backend".to_string())
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Esc)),
            SwitcherAction::Cancel
        );
    }

    #[test]
    fn folders_can_be_named_selected_and_cleared() {
        let mut switcher = test_switcher(vec![scope(7, "")]);
        switcher.handle_key(key(KeyCode::Char('f')));
        for ch in "Work".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        let prompt_rendered = render_text(&switcher, 80, 14);
        assert!(prompt_rendered.contains("New Scope Folder"));
        assert!(prompt_rendered.contains("Folder Name"));
        assert!(prompt_rendered.contains("Work"));

        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert_eq!(switcher.layout.folders[0].name, "Work");

        switcher.handle_key(key(KeyCode::Up));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('m'))),
            SwitcherAction::None
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Down)),
            SwitcherAction::None
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert_eq!(
            switcher.layout.folders[0].scopes,
            vec![scope_key(&switcher.scopes[0])]
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('u'))),
            SwitcherAction::SaveLayout
        );
        assert!(switcher.layout.folders[0].scopes.is_empty());
    }

    #[test]
    fn scopes_reorder_and_number_navigation_targets_root_and_folder_items() {
        let mut switcher = test_switcher(vec![scope(1, ""), scope(2, "")]);
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char(']'))),
            SwitcherAction::SaveLayout
        );
        assert_eq!(switcher.scopes[0].id, 2);
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('2'))),
            SwitcherAction::None
        );
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(1)
        );

        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec![scope_key(&switcher.scopes[0])],
            collapsed: false,
        });
        for ch in "1.1".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(2)
        );
        switcher.handle_key(key(KeyCode::Char('9')));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::None
        );
    }

    #[test]
    fn numeric_navigation_supports_multi_digit_folder_and_item_numbers() {
        let scopes: Vec<ScopeInfo> = (1..=10).map(|id| scope(id, "")).collect();
        let mut switcher = test_switcher(scopes);
        switcher.layout.folders = (1..=10)
            .map(|index| Folder {
                name: format!("Folder {index}"),
                scopes: if index == 10 {
                    switcher.scopes.iter().map(scope_key).collect()
                } else {
                    Vec::new()
                },
                collapsed: false,
            })
            .collect();
        for ch in "10.10".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(10)
        );
    }

    #[test]
    fn numeric_navigation_supports_multi_digit_top_level_numbers() {
        let mut switcher = test_switcher((1..=12).map(|id| scope(id, "")).collect());
        for ch in "12".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(12)
        );
    }

    #[test]
    fn empty_folder_name_can_be_cancelled_without_creating_a_folder() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.handle_key(key(KeyCode::Char('f')));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::None
        );
        assert!(switcher.layout.folders.is_empty());
        assert_eq!(
            switcher.handle_key(key(KeyCode::Esc)),
            SwitcherAction::Cancel
        );
    }

    #[test]
    fn folder_prompt_ignores_control_key_combinations() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.handle_key(key(KeyCode::Char('f')));
        switcher.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(matches!(
            &switcher.mode,
            SwitcherMode::NewFolder { name } if name.is_empty()
        ));
    }

    #[test]
    fn dedup_folders_removes_duplicate_scope_keys_and_clamps_selected() {
        let mut switcher = ScopeSwitcher::new(vec![scope(1, "")], 99, true);
        assert_eq!(switcher.selected, switcher.visible_rows().len() - 1);
        switcher.layout.folders = vec![
            Folder {
                name: "Work".to_string(),
                scopes: vec![":1".to_string(), ":1".to_string()],
                collapsed: false,
            },
            Folder {
                name: "Personal".to_string(),
                scopes: vec![":1".to_string()],
                collapsed: false,
            },
        ];
        switcher.dedup_folders();
        assert_eq!(switcher.layout.folders[0].scopes, vec![":1"]);
        assert!(switcher.layout.folders[1].scopes.is_empty());
    }

    #[test]
    fn persisted_folder_and_order_layout_round_trips() {
        let path = std::env::temp_dir().join(format!(
            "harp-switcher-test-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut switcher = test_switcher(vec![scope(1, ""), scope(2, "")]);
        switcher.layout_file = Some(path.clone());
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec![scope_key(&switcher.scopes[0])],
            collapsed: false,
        });
        switcher.persist_scope_order().unwrap();
        let mut reloaded = test_switcher(vec![scope(1, ""), scope(2, "")]);
        reloaded.layout_file = Some(path.clone());
        reloaded.load_layout();
        assert_eq!(reloaded.layout.folders[0].name, "Work");
        assert_eq!(
            reloaded.layout.order,
            vec![":1".to_string(), ":2".to_string()]
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn invalid_saved_layout_is_reported() {
        let path = std::env::temp_dir().join(format!(
            "harp-switcher-invalid-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"not-json").unwrap();
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout_file = Some(path.clone());
        switcher.load_layout();
        assert!(
            switcher
                .load_error
                .as_deref()
                .unwrap()
                .contains("Invalid switcher settings")
        );
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn layout_write_failure_is_returned_to_the_caller() {
        let blocker = std::env::temp_dir().join(format!(
            "harp-switcher-blocker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&blocker, b"file").unwrap();
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout_file = Some(blocker.join("settings.json"));
        switcher.handle_key(key(KeyCode::Char('f')));
        for ch in "Work".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert!(matches!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::LayoutError(_)
        ));
        let _ = std::fs::remove_file(blocker);
    }

    #[test]
    fn moving_scope_can_be_cancelled_and_folder_selection_is_explicit() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders = vec![
            Folder {
                name: "Work".to_string(),
                scopes: Vec::new(),
                collapsed: false,
            },
            Folder {
                name: "Personal".to_string(),
                scopes: Vec::new(),
                collapsed: false,
            },
        ];
        switcher.handle_key(key(KeyCode::Char('m')));
        switcher.handle_key(key(KeyCode::Down));
        switcher.handle_key(key(KeyCode::Esc));
        assert!(
            switcher
                .layout
                .folders
                .iter()
                .all(|folder| folder.scopes.is_empty())
        );

        switcher.handle_key(key(KeyCode::Char('m')));
        switcher.handle_key(key(KeyCode::Down));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert_eq!(
            switcher.layout.folders[0].scopes,
            vec![scope_key(&switcher.scopes[0])]
        );
    }

    #[test]
    fn move_chooser_accepts_multi_digit_folder_numbers() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders = (1..=10)
            .map(|index| Folder {
                name: format!("Folder {index}"),
                scopes: Vec::new(),
                collapsed: false,
            })
            .collect();
        switcher.handle_key(key(KeyCode::Char('m')));
        for ch in "10".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        switcher.handle_key(key(KeyCode::Backspace));
        assert!(matches!(
            &switcher.mode,
            SwitcherMode::Move { number_buf, .. } if number_buf == "1"
        ));
        switcher.handle_key(key(KeyCode::Char('0')));
        let rendered = render_text(&switcher, 90, 18);
        assert!(rendered.contains("> 10 Folder 10"));
        assert!(rendered.contains("dest: 10"));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert_eq!(
            switcher.layout.folders[9].scopes,
            vec![scope_key(&switcher.scopes[0])]
        );
    }

    #[test]
    fn move_chooser_renders_destination_list_and_highlight() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders = vec![
            Folder {
                name: "Work".to_string(),
                scopes: Vec::new(),
                collapsed: false,
            },
            Folder {
                name: "Personal".to_string(),
                scopes: Vec::new(),
                collapsed: false,
            },
        ];
        switcher.handle_key(key(KeyCode::Char('m')));
        switcher.handle_key(key(KeyCode::Down));
        let rendered = render_text(&switcher, 90, 16);
        assert!(rendered.contains("Move Scope"));
        assert!(rendered.contains("0 Top level"));
        assert!(rendered.contains("1 Work"));
        assert!(rendered.contains("> 1 Work"));
        assert!(rendered.contains("2 Personal"));
    }

    #[test]
    fn zero_is_rejected_for_root_folder_and_item_numbers() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec![scope_key(&switcher.scopes[0])],
            collapsed: false,
        });
        switcher.handle_key(key(KeyCode::Char('0')));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::None
        );
        for input in ["0.1", "1.0"] {
            for ch in input.chars() {
                switcher.handle_key(key(KeyCode::Char(ch)));
            }
            assert_eq!(
                switcher.handle_key(key(KeyCode::Enter)),
                SwitcherAction::None
            );
        }
    }

    #[test]
    fn stale_folder_keys_do_not_create_gaps_in_visible_item_numbers() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec!["closed-host:99".to_string(), scope_key(&switcher.scopes[0])],
            collapsed: false,
        });
        for ch in "1.1".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(1)
        );
        assert_eq!(
            switcher
                .folder_scope_entries(0)
                .into_iter()
                .map(|(_, s)| s)
                .collect::<Vec<_>>(),
            vec![&switcher.scopes[0]]
        );
    }

    #[test]
    fn reordering_folder_items_updates_their_numeric_order() {
        let mut switcher = test_switcher(vec![scope(1, ""), scope(2, "")]);
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec![
                scope_key(&switcher.scopes[0]),
                scope_key(&switcher.scopes[1]),
            ],
            collapsed: false,
        });
        switcher.select_scope(2);
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('['))),
            SwitcherAction::SaveLayout
        );
        assert_eq!(switcher.layout.folders[0].scopes, vec![":2", ":1"]);
        for ch in "1.1".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(2)
        );
    }

    #[test]
    fn multi_select_moves_and_unfiles_multiple_scopes() {
        let mut switcher = test_switcher(vec![scope(1, ""), scope(2, ""), scope(3, "")]);
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: Vec::new(),
            collapsed: false,
        });

        switcher.handle_key(key(KeyCode::Char(' ')));
        switcher.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(switcher.marked_scopes.len(), 2);

        switcher.handle_key(key(KeyCode::Char('m')));
        assert!(matches!(
            &switcher.mode,
            SwitcherMode::Move { scopes, .. } if scopes == &[":1", ":2"]
        ));
        switcher.handle_key(key(KeyCode::Char('1')));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert_eq!(switcher.layout.folders[0].scopes, vec![":1", ":2"]);
        assert!(switcher.marked_scopes.is_empty());

        switcher.select_scope(1);
        switcher.handle_key(key(KeyCode::Char(' ')));
        switcher.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('u'))),
            SwitcherAction::SaveLayout
        );
        assert!(switcher.layout.folders[0].scopes.is_empty());
    }

    #[test]
    fn folders_are_visible_collapsible_and_deletable() {
        let mut switcher = test_switcher(vec![scope(1, "")]);
        switcher.layout.folders.push(Folder {
            name: "Work".to_string(),
            scopes: vec![scope_key(&switcher.scopes[0])],
            collapsed: false,
        });
        let expanded = render_text(&switcher, 90, 14);
        assert!(expanded.contains("▼ 1. Work/ (1 scope)"));
        assert!(expanded.contains("1.1 scope-1"));

        switcher.selected = 0;
        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::SaveLayout
        );
        assert!(switcher.layout.folders[0].collapsed);
        let collapsed = render_text(&switcher, 90, 14);
        assert!(collapsed.contains("▶ 1. Work/ (1 scope)"));
        assert!(!collapsed.contains("1.1 scope-1"));

        assert_eq!(
            switcher.handle_key(key(KeyCode::Char('d'))),
            SwitcherAction::SaveLayout
        );
        assert!(switcher.layout.folders.is_empty());
    }

    #[test]
    fn telescope_slash_search_filters_and_attaches() {
        let mut scopes = vec![scope(1, ""), scope(2, ""), scope(3, "prod")];
        scopes[0].name = "alpha-api".to_string();
        scopes[1].name = "harp-frontend".to_string();
        scopes[2].name = "backend-worker".to_string();
        let mut switcher = test_switcher(scopes);

        switcher.handle_key(key(KeyCode::Char('/')));
        for ch in "bknd".chars() {
            switcher.handle_key(key(KeyCode::Char(ch)));
        }
        let rendered = render_text(&switcher, 90, 14);
        assert!(rendered.contains("Find Scope"));
        assert!(rendered.contains("Search (1/3)"));
        assert!(rendered.contains("backend-worker"));

        assert_eq!(
            switcher.handle_key(key(KeyCode::Enter)),
            SwitcherAction::Attach(3)
        );
    }

    #[test]
    fn selecting_scope_prefers_local_scope_when_ids_collide() {
        let mut switcher = test_switcher(vec![scope(9, "remote"), scope(9, "")]);
        switcher.select_scope(9);
        assert_eq!(
            switcher
                .selected_scope_index()
                .map(|i| switcher.scopes[i].host.as_str()),
            Some("")
        );
    }

    #[test]
    fn rename_modal_edits_and_confirms() {
        let mut modal = RenameModal::new("old");
        modal.handle_key(key(KeyCode::Backspace));
        modal.handle_key(key(KeyCode::Backspace));
        modal.handle_key(key(KeyCode::Backspace));
        for ch in "backend".chars() {
            modal.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(
            modal.handle_key(key(KeyCode::Enter)),
            RenameAction::Confirm("backend".to_string())
        );
        assert_eq!(modal.handle_key(key(KeyCode::Esc)), RenameAction::Cancel);
    }
}
