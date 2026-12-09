//! Unified text selection and keyboard copy mode over terminal projections.
//!
//! Coordinates are tracked in **absolute buffer rows** (`0 .. total_scrollback + screen_rows`),
//! where row `0` is the oldest line in scrollback history and
//! `total_scrollback .. total_scrollback + screen_rows` is the live bottom screen.
//! This keeps selections anchored to their underlying text across scrollback
//! navigation and mode switches (`Mode::Managing` <-> `Mode::Interacting`).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::Rect,
    prelude::Buffer,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph, Widget},
};
use tui_term::{vt100, widget::PseudoTerminal};

use crate::projections::SCROLLBACK_LINES;

/// Background color used to highlight selected cells (`Indexed(27)` royal blue).
pub const SELECTION_BG: Color = Color::Indexed(27);
/// Foreground color used on selected cells so every syntax color stays legible.
pub const SELECTION_FG: Color = Color::White;

/// A cell coordinate in the full scrollback + visible screen buffer.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub struct CellPos {
    pub row: usize,
    pub col: u16,
}

impl CellPos {
    pub const fn new(row: usize, col: u16) -> Self {
        Self { row, col }
    }
}

/// Selection snap granularity.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SelectionGranularity {
    /// Character-level stream selection (single-click drag or `Space`/`v` in CopyMode).
    Char,
    /// Word/token-level selection (double-click + optional drag).
    Word,
    /// Logical line selection (triple-click + optional drag, or `V` in CopyMode).
    Line,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum CharClass {
    Word,
    Punct,
    Blank,
}

/// Live selection on a pane, preserved across Managing <-> Interacting mode switches.
#[derive(Clone, Debug)]
pub struct PaneSelection {
    pub pane_id: usize,
    granularity: SelectionGranularity,
    /// Initial selection span `(start, end)` at mouse-down. For `Char`
    /// granularity `origin.0 == origin.1`; for `Word`/`Line` it holds the
    /// initial word or logical line bounds so dragging in either direction
    /// preserves the origin unit.
    origin: (CellPos, CellPos),
    head: CellPos,
    dragging: bool,
    /// `false` on a single-click press until pointer movement arrives, so plain
    /// clicks focus/clear without leaving a 1-cell highlight behind.
    active: bool,
    cached_range: Option<(CellPos, CellPos)>,
}

impl PaneSelection {
    /// Begins a mouse selection gesture at viewport coordinates `(view_col, view_row)`
    /// for `click_count` (`1` = char drag, `2` = word, `3+` = line).
    pub fn start_mouse(
        pane_id: usize,
        parser: &mut vt100::Parser,
        scroll_offset: usize,
        view_col: u16,
        view_row: u16,
        click_count: u8,
    ) -> Option<Self> {
        let (rows, cols) = parser.screen().size();
        if rows == 0 || cols == 0 {
            return None;
        }
        let total = parser_total_scrollback(parser);
        let offset = scroll_offset.min(total);
        let clamped_row = view_row.min(rows.saturating_sub(1));
        let clamped_col = view_col.min(cols.saturating_sub(1));
        let abs_row = (total - offset) + usize::from(clamped_row);

        let mut sel = match click_count {
            0 | 1 => {
                let col = lead_col_at(parser, total, abs_row, clamped_col);
                let pos = CellPos::new(abs_row, col);
                Self {
                    pane_id,
                    granularity: SelectionGranularity::Char,
                    origin: (pos, pos),
                    head: pos,
                    dragging: true,
                    active: false,
                    cached_range: None,
                }
            }
            2 => {
                let span = word_span_at(parser, total, abs_row, clamped_col)?;
                Self {
                    pane_id,
                    granularity: SelectionGranularity::Word,
                    origin: span,
                    head: span.1,
                    dragging: true,
                    active: true,
                    cached_range: Some(span),
                }
            }
            _ => {
                let span = line_span_at(parser, total, rows, cols, abs_row);
                Self {
                    pane_id,
                    granularity: SelectionGranularity::Line,
                    origin: span,
                    head: span.1,
                    dragging: true,
                    active: true,
                    cached_range: Some(span),
                }
            }
        };
        sel.cached_range = sel.ordered_range(parser);
        Some(sel)
    }

    /// Updates an in-progress mouse drag to viewport coordinates `(view_col, view_row)`.
    pub fn update_drag(
        &mut self,
        parser: &mut vt100::Parser,
        scroll_offset: usize,
        view_col: u16,
        view_row: u16,
    ) {
        if !self.dragging {
            return;
        }
        let (rows, cols) = parser.screen().size();
        if rows == 0 || cols == 0 {
            return;
        }
        let total = parser_total_scrollback(parser);
        let offset = scroll_offset.min(total);
        let clamped_row = view_row.min(rows.saturating_sub(1));
        let clamped_col = view_col.min(cols.saturating_sub(1));
        let abs_row = (total - offset) + usize::from(clamped_row);

        match self.granularity {
            SelectionGranularity::Char => {
                let col = lead_col_at(parser, total, abs_row, clamped_col);
                let next = CellPos::new(abs_row, col);
                if next != self.origin.0 {
                    self.active = true;
                }
                self.head = next;
            }
            SelectionGranularity::Word => {
                let target =
                    word_span_at(parser, total, abs_row, clamped_col).unwrap_or_else(|| {
                        let col = lead_col_at(parser, total, abs_row, clamped_col);
                        (CellPos::new(abs_row, col), CellPos::new(abs_row, col))
                    });
                self.head = if target.0 >= self.origin.0 {
                    target.1
                } else {
                    target.0
                };
                self.active = true;
            }
            SelectionGranularity::Line => {
                let target = line_span_at(parser, total, rows, cols, abs_row);
                self.head = if target.0 >= self.origin.0 {
                    target.1
                } else {
                    target.0
                };
                self.active = true;
            }
        }
        self.cached_range = self.ordered_range(parser);
    }

    /// Completes a mouse drag. Returns `true` if a non-empty selection remains
    /// active, or `false` if the gesture was just a click without dragging.
    pub fn finish_drag(&mut self) -> bool {
        self.dragging = false;
        self.active
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Shifts selection rows when new lines push the oldest rows out of a full
    /// `SCROLLBACK_LINES` history buffer. Returns `false` if the entire
    /// selection scrolled off the top.
    #[allow(dead_code)]
    pub fn adjust_for_evicted_rows(&mut self, evicted: usize) -> bool {
        if evicted == 0 {
            return true;
        }
        let max_row = self.origin.0.row.max(self.origin.1.row).max(self.head.row);
        if max_row < evicted {
            return false;
        }
        self.origin.0.row = self.origin.0.row.saturating_sub(evicted);
        self.origin.1.row = self.origin.1.row.saturating_sub(evicted);
        self.head.row = self.head.row.saturating_sub(evicted);
        if let Some((start, end)) = &mut self.cached_range {
            start.row = start.row.saturating_sub(evicted);
            end.row = end.row.saturating_sub(evicted);
        }
        true
    }

    /// Ordered inclusive `(start, end)` cell coordinates of the selection.
    pub fn ordered_range(&self, parser: &mut vt100::Parser) -> Option<(CellPos, CellPos)> {
        if !self.active {
            return None;
        }
        let (rows, cols) = parser.screen().size();
        if rows == 0 || cols == 0 {
            return None;
        }
        let total = parser_total_scrollback(parser);
        let max_abs_row = total + usize::from(rows.saturating_sub(1));

        let (raw_start, raw_end) = match self.granularity {
            SelectionGranularity::Char => {
                if self.head >= self.origin.0 {
                    (self.origin.0, self.head)
                } else {
                    (self.head, self.origin.0)
                }
            }
            SelectionGranularity::Word | SelectionGranularity::Line => {
                if self.head >= self.origin.0 {
                    (self.origin.0, self.head.max(self.origin.1))
                } else {
                    (self.head, self.origin.1)
                }
            }
        };

        let s_row = raw_start.row.min(max_abs_row);
        let e_row = raw_end.row.min(max_abs_row);
        let s_col = lead_col_at(
            parser,
            total,
            s_row,
            raw_start.col.min(cols.saturating_sub(1)),
        );
        let e_col = end_col_at(
            parser,
            total,
            e_row,
            raw_end.col.min(cols.saturating_sub(1)),
        );
        Some((CellPos::new(s_row, s_col), CellPos::new(e_row, e_col)))
    }

    /// Extracts the selected text from `parser`, preserving interior spaces and
    /// soft-wrapped lines while trimming trailing row padding.
    pub fn extract_text(&self, parser: &mut vt100::Parser) -> String {
        let Some((start, end)) = self.ordered_range(parser) else {
            return String::new();
        };
        extract_range_text(parser, start, end)
    }

    /// Overlays the selection highlight onto `inner` in `buf`, highlighting
    /// only the underlying text span on each row rather than trailing/empty space.
    pub fn render_highlight(
        &self,
        screen: &vt100::Screen,
        total_scrollback: usize,
        scroll_offset: usize,
        inner: Rect,
        buf: &mut Buffer,
    ) {
        let Some((start, end)) = self.cached_range else {
            return;
        };
        render_range_highlight(
            screen,
            total_scrollback,
            scroll_offset,
            start,
            end,
            inner,
            buf,
        );
    }
}

/// Result of feeding a key press to [`CopyMode`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CopyAction {
    /// Stay in copy mode.
    None,
    /// Copy text and exit copy mode.
    CopyAndExit,
    /// Exit copy mode without copying.
    Exit,
}

/// Freeze-frame keyboard copy/visual mode over the focused projection (with full
/// scrollback history).
pub struct CopyMode {
    pub pane_id: usize,
    parser: vt100::Parser,
    total_scrollback: usize,
    scroll_offset: usize,
    cols: u16,
    rows: u16,
    cursor: CellPos,
    anchor: Option<(CellPos, SelectionGranularity)>,
    cached_range: Option<(CellPos, CellPos)>,
}

impl CopyMode {
    /// Snapshots `src` (including scrollback history and current scroll offset)
    /// into a private copy-mode buffer. If `seed_selection` belongs to `pane_id`
    /// and is active, initializes the anchor and cursor from it.
    pub fn new(
        pane_id: usize,
        src: &mut vt100::Parser,
        initial_scroll: usize,
        seed_selection: Option<&PaneSelection>,
    ) -> Option<Self> {
        let (rows, cols) = src.screen().size();
        if rows == 0 || cols == 0 {
            return None;
        }
        let frozen = clone_parser_with_scrollback(src);
        let mut temp = frozen;
        let total = parser_total_scrollback(&mut temp);
        let scroll_offset = initial_scroll.min(total);
        temp.screen_mut().set_scrollback(scroll_offset);

        let (cur_view_row, cur_view_col) = src.screen().cursor_position();
        let default_cursor = CellPos::new(
            (total - scroll_offset) + usize::from(cur_view_row.min(rows.saturating_sub(1))),
            cur_view_col.min(cols.saturating_sub(1)),
        );

        let (anchor, cursor) = if let Some(sel) = seed_selection
            && sel.pane_id == pane_id
            && let Some((start, end)) = sel.ordered_range(&mut temp)
        {
            let gran = match sel.granularity {
                SelectionGranularity::Line => SelectionGranularity::Line,
                _ => SelectionGranularity::Char,
            };
            (Some((start, gran)), end)
        } else {
            (None, default_cursor)
        };

        let mut cm = Self {
            pane_id,
            parser: temp,
            total_scrollback: total,
            scroll_offset,
            cols,
            rows,
            cursor,
            anchor,
            cached_range: None,
        };
        cm.ensure_cursor_visible();
        cm.cached_range = cm.ordered_range();
        Some(cm)
    }

    /// Handles keyboard navigation, visual anchoring, copy, and exit in CopyMode.
    pub fn handle_key(&mut self, key: KeyEvent) -> CopyAction {
        if key.kind == KeyEventKind::Release {
            return CopyAction::None;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let plain = key.modifiers == KeyModifiers::NONE;

        if ctrl
            && shift
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
            && key.kind == KeyEventKind::Press
        {
            return CopyAction::CopyAndExit;
        }

        if ctrl {
            match key.code {
                KeyCode::Char('u') => {
                    self.move_vertical(-(i64::from(self.rows.max(2)) / 2));
                }
                KeyCode::Char('d') => {
                    self.move_vertical(i64::from(self.rows.max(2)) / 2);
                }
                KeyCode::Char('b') => {
                    self.move_vertical(-i64::from(self.rows.saturating_sub(1).max(1)));
                }
                KeyCode::Char('f') => {
                    self.move_vertical(i64::from(self.rows.saturating_sub(1).max(1)));
                }
                _ => {}
            }
            self.cached_range = self.ordered_range();
            return CopyAction::None;
        }

        match key.code {
            KeyCode::Char(' ') | KeyCode::Char('v') if plain => {
                self.anchor = Some((self.cursor, SelectionGranularity::Char));
            }
            KeyCode::Char('V') if key.modifiers - KeyModifiers::SHIFT == KeyModifiers::NONE => {
                self.anchor = Some((self.cursor, SelectionGranularity::Line));
            }
            KeyCode::Enter | KeyCode::Char('y') if plain && key.kind == KeyEventKind::Press => {
                return CopyAction::CopyAndExit;
            }
            KeyCode::Char('q') | KeyCode::Esc if plain && key.kind == KeyEventKind::Press => {
                return CopyAction::Exit;
            }
            KeyCode::Up | KeyCode::Char('k') if plain => self.move_vertical(-1),
            KeyCode::Down | KeyCode::Char('j') if plain => self.move_vertical(1),
            KeyCode::Left | KeyCode::Char('h') if plain => self.move_horizontal(-1),
            KeyCode::Right | KeyCode::Char('l') if plain => self.move_horizontal(1),
            KeyCode::Char('0') | KeyCode::Home if plain => {
                self.cursor.col = 0;
            }
            KeyCode::Char('^') if key.modifiers - KeyModifiers::SHIFT == KeyModifiers::NONE => {
                self.cursor.col = first_non_blank_col(
                    &mut self.parser,
                    self.total_scrollback,
                    self.cursor.row,
                    self.cols,
                );
            }
            KeyCode::Char('$') | KeyCode::End
                if key.modifiers - KeyModifiers::SHIFT == KeyModifiers::NONE =>
            {
                self.cursor.col = last_non_blank_col(
                    &mut self.parser,
                    self.total_scrollback,
                    self.cursor.row,
                    self.cols,
                );
            }
            KeyCode::Char('w') if plain => self.move_word_forward(),
            KeyCode::Char('b') if plain => self.move_word_backward(),
            KeyCode::Char('e') if plain => self.move_word_end(),
            KeyCode::Char('g') if plain => {
                self.cursor = CellPos::new(0, 0);
                self.ensure_cursor_visible();
            }
            KeyCode::Char('G') if key.modifiers - KeyModifiers::SHIFT == KeyModifiers::NONE => {
                let bottom = self.total_scrollback + usize::from(self.rows.saturating_sub(1));
                self.cursor.row = bottom;
                self.ensure_cursor_visible();
            }
            KeyCode::PageUp if plain => {
                self.move_vertical(-i64::from(self.rows.saturating_sub(1).max(1)));
            }
            KeyCode::PageDown if plain => {
                self.move_vertical(i64::from(self.rows.saturating_sub(1).max(1)));
            }
            _ => {}
        }

        self.cached_range = self.ordered_range();
        CopyAction::None
    }

    pub fn scroll_wheel(&mut self, delta: i64) {
        let next = i64::try_from(self.scroll_offset)
            .unwrap_or_default()
            .saturating_add(delta)
            .clamp(0, i64::try_from(self.total_scrollback).unwrap_or_default())
            as usize;
        self.scroll_offset = next;
        self.parser.screen_mut().set_scrollback(self.scroll_offset);
        let top_row = self.total_scrollback - self.scroll_offset;
        let bottom_row = top_row + usize::from(self.rows.saturating_sub(1));
        self.cursor.row = self.cursor.row.clamp(top_row, bottom_row);
        self.cached_range = self.ordered_range();
    }

    fn move_horizontal(&mut self, dx: i32) {
        let max_col = i32::from(self.cols.saturating_sub(1));
        let next = (i32::from(self.cursor.col) + dx).clamp(0, max_col) as u16;
        let lead = lead_col_at(
            &mut self.parser,
            self.total_scrollback,
            self.cursor.row,
            next,
        );
        self.cursor.col = if dx > 0 && lead < next {
            if i32::from(next) < max_col {
                next + 1
            } else {
                self.cursor.col
            }
        } else {
            lead
        };
    }

    fn move_vertical(&mut self, dy: i64) {
        let max_row =
            i64::try_from(self.total_scrollback + usize::from(self.rows.saturating_sub(1)))
                .unwrap_or_default();
        let cur = i64::try_from(self.cursor.row).unwrap_or_default();
        self.cursor.row = cur.saturating_add(dy).clamp(0, max_row) as usize;
        self.cursor.col = lead_col_at(
            &mut self.parser,
            self.total_scrollback,
            self.cursor.row,
            self.cursor.col,
        );
        self.ensure_cursor_visible();
    }

    fn move_word_forward(&mut self) {
        let max_row = self.total_scrollback + usize::from(self.rows.saturating_sub(1));
        let mut row = self.cursor.row;
        let mut col = self.cursor.col;
        let start_class = cell_class_at(&mut self.parser, self.total_scrollback, row, col);

        // Step past current token if non-blank.
        if start_class != CharClass::Blank {
            loop {
                if col + 1 < self.cols {
                    col += 1;
                    if cell_class_at(&mut self.parser, self.total_scrollback, row, col)
                        != start_class
                    {
                        break;
                    }
                } else if row < max_row {
                    row += 1;
                    col = 0;
                    break;
                } else {
                    self.cursor = CellPos::new(row, col);
                    self.ensure_cursor_visible();
                    return;
                }
            }
        }

        // Skip blanks to the start of the next word/punct token.
        loop {
            if cell_class_at(&mut self.parser, self.total_scrollback, row, col) != CharClass::Blank
            {
                break;
            }
            if col + 1 < self.cols {
                col += 1;
            } else if row < max_row {
                row += 1;
                col = 0;
            } else {
                break;
            }
        }

        self.cursor = CellPos::new(
            row,
            lead_col_at(&mut self.parser, self.total_scrollback, row, col),
        );
        self.ensure_cursor_visible();
    }

    fn move_word_backward(&mut self) {
        let mut row = self.cursor.row;
        let mut col = self.cursor.col;

        // Step left once first.
        if col > 0 {
            col -= 1;
        } else if row > 0 {
            row -= 1;
            col = self.cols.saturating_sub(1);
        } else {
            return;
        }

        // Skip blanks backward.
        loop {
            if cell_class_at(&mut self.parser, self.total_scrollback, row, col) != CharClass::Blank
            {
                break;
            }
            if col > 0 {
                col -= 1;
            } else if row > 0 {
                row -= 1;
                col = self.cols.saturating_sub(1);
            } else {
                self.cursor = CellPos::new(0, 0);
                self.ensure_cursor_visible();
                return;
            }
        }

        let target_class = cell_class_at(&mut self.parser, self.total_scrollback, row, col);
        while col > 0
            && cell_class_at(&mut self.parser, self.total_scrollback, row, col - 1) == target_class
        {
            col -= 1;
        }

        self.cursor = CellPos::new(
            row,
            lead_col_at(&mut self.parser, self.total_scrollback, row, col),
        );
        self.ensure_cursor_visible();
    }

    fn move_word_end(&mut self) {
        let max_row = self.total_scrollback + usize::from(self.rows.saturating_sub(1));
        let mut row = self.cursor.row;
        let mut col = self.cursor.col;

        if col + 1 < self.cols {
            col += 1;
        } else if row < max_row {
            row += 1;
            col = 0;
        } else {
            return;
        }

        loop {
            if cell_class_at(&mut self.parser, self.total_scrollback, row, col) != CharClass::Blank
            {
                break;
            }
            if col + 1 < self.cols {
                col += 1;
            } else if row < max_row {
                row += 1;
                col = 0;
            } else {
                break;
            }
        }

        let target_class = cell_class_at(&mut self.parser, self.total_scrollback, row, col);
        while col + 1 < self.cols
            && cell_class_at(&mut self.parser, self.total_scrollback, row, col + 1) == target_class
        {
            col += 1;
        }

        self.cursor = CellPos::new(
            row,
            lead_col_at(&mut self.parser, self.total_scrollback, row, col),
        );
        self.ensure_cursor_visible();
    }

    fn ensure_cursor_visible(&mut self) {
        let top_row = self.total_scrollback - self.scroll_offset;
        let bottom_row = top_row + usize::from(self.rows.saturating_sub(1));
        if self.cursor.row < top_row {
            self.scroll_offset =
                (self.total_scrollback - self.cursor.row).min(self.total_scrollback);
        } else if self.cursor.row > bottom_row {
            let new_top = self
                .cursor
                .row
                .saturating_sub(usize::from(self.rows.saturating_sub(1)));
            self.scroll_offset = self.total_scrollback.saturating_sub(new_top);
        }
        self.parser.screen_mut().set_scrollback(self.scroll_offset);
    }

    fn ordered_range(&mut self) -> Option<(CellPos, CellPos)> {
        let (anchor, gran) = self.anchor?;
        match gran {
            SelectionGranularity::Line => {
                let a_span = line_span_at(
                    &mut self.parser,
                    self.total_scrollback,
                    self.rows,
                    self.cols,
                    anchor.row,
                );
                let c_span = line_span_at(
                    &mut self.parser,
                    self.total_scrollback,
                    self.rows,
                    self.cols,
                    self.cursor.row,
                );
                if c_span.0 >= a_span.0 {
                    Some((a_span.0, c_span.1))
                } else {
                    Some((c_span.0, a_span.1))
                }
            }
            _ => {
                let (raw_s, raw_e) = if self.cursor >= anchor {
                    (anchor, self.cursor)
                } else {
                    (self.cursor, anchor)
                };
                let s_col = lead_col_at(
                    &mut self.parser,
                    self.total_scrollback,
                    raw_s.row,
                    raw_s.col,
                );
                let e_col = end_col_at(
                    &mut self.parser,
                    self.total_scrollback,
                    raw_e.row,
                    raw_e.col,
                );
                Some((
                    CellPos::new(raw_s.row, s_col),
                    CellPos::new(raw_e.row, e_col),
                ))
            }
        }
    }

    /// Returns the text to copy: the selected region when anchored, otherwise
    /// the visible viewport text.
    pub fn copy_text(&mut self) -> String {
        if let Some((start, end)) = self.ordered_range() {
            extract_range_text(&mut self.parser, start, end)
        } else {
            let top = self.total_scrollback - self.scroll_offset;
            let bottom = top + usize::from(self.rows.saturating_sub(1));
            extract_range_text(
                &mut self.parser,
                CellPos::new(top, 0),
                CellPos::new(bottom, self.cols.saturating_sub(1)),
            )
        }
    }

    /// Renders CopyMode inside `pane_area` (the focused pane's bordered rect).
    pub fn render_in_pane(&self, pane_area: Rect, buf: &mut Buffer) {
        let block = Block::bordered()
            .title(Span::styled(
                " COPY ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(pane_area);
        Clear.render(pane_area, buf);
        block.render(pane_area, buf);
        if inner.width == 0 || inner.height == 0 {
            return;
        }

        PseudoTerminal::new(self.parser.screen()).render(inner, buf);

        if let Some((start, end)) = self.cached_range {
            render_range_highlight(
                self.parser.screen(),
                self.total_scrollback,
                self.scroll_offset,
                start,
                end,
                inner,
                buf,
            );
        }

        let top_row = self.total_scrollback - self.scroll_offset;
        if self.cursor.row >= top_row {
            let view_row = self.cursor.row - top_row;
            if view_row < usize::from(inner.height) && self.cursor.col < inner.width {
                let cell = &mut buf[(inner.x + self.cursor.col, inner.y + view_row as u16)];
                cell.set_style(
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
    }

    /// Renders the CopyMode status bar hint at the bottom of the screen.
    pub fn render_status(&self, status_area: Rect, buf: &mut Buffer) {
        if status_area.width == 0 || status_area.height == 0 {
            return;
        }
        Clear.render(status_area, buf);
        let hint = if self.anchor.is_some() {
            " hjkl/w/b/e: extend · y/Enter: copy · q/Esc: cancel"
        } else {
            " Space/v: select · V: line · hjkl/w/b/PgUp/g/G: move · y/Enter: copy screen · q/Esc: quit"
        };
        let line = Line::from(vec![
            Span::styled(
                " COPY ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(hint, Style::default().fg(Color::Gray)),
        ]);
        Paragraph::new(line).render(status_area, buf);
    }
}

/// Number of scrolled-off history rows currently stored in `parser`.
pub fn parser_total_scrollback(parser: &mut vt100::Parser) -> usize {
    let saved = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(usize::MAX);
    let total = parser.screen().scrollback();
    parser.screen_mut().set_scrollback(saved);
    total
}

fn clone_parser_with_scrollback(src: &mut vt100::Parser) -> vt100::Parser {
    let saved = src.screen().scrollback();
    let (rows, cols) = src.screen().size();
    let mut dst = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);

    if src.screen().alternate_screen() {
        src.screen_mut().set_scrollback(0);
        dst.process(&src.screen().state_formatted());
        src.screen_mut().set_scrollback(saved);
        return dst;
    }

    src.screen_mut().set_scrollback(usize::MAX);
    let total = src.screen().scrollback();
    let mut history = Vec::new();
    let mut start = 0usize;
    while start < total {
        src.screen_mut().set_scrollback(total - start);
        let take = (total - start).min(usize::from(rows));
        for line in src.screen().rows_formatted(0, cols).take(take) {
            history.extend_from_slice(&line);
            history.extend_from_slice(b"\r\n");
        }
        start += take;
    }
    if total > 0 {
        for _ in 0..usize::from(rows.saturating_sub(1)) {
            history.extend_from_slice(b"\r\n");
        }
        dst.process(&history);
    }
    src.screen_mut().set_scrollback(0);
    dst.process(&src.screen().state_formatted());
    src.screen_mut().set_scrollback(saved);
    dst
}

/// Calls `f(screen, view_row)` with `parser` positioned so `abs_row` is visible
/// at `view_row`, then restores the previous scrollback offset.
fn with_abs_row<R>(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    f: impl FnOnce(&vt100::Screen, u16) -> R,
) -> R {
    let saved = parser.screen().scrollback();
    let (rows, _) = parser.screen().size();
    let (offset, view_row) = if abs_row < total_scrollback {
        (total_scrollback - abs_row, 0u16)
    } else {
        let vr = (abs_row - total_scrollback).min(usize::from(rows.saturating_sub(1))) as u16;
        (0usize, vr)
    };
    parser.screen_mut().set_scrollback(offset);
    let res = f(parser.screen(), view_row);
    parser.screen_mut().set_scrollback(saved);
    res
}

fn lead_col_at(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    col: u16,
) -> u16 {
    if col == 0 {
        return 0;
    }
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        if screen
            .cell(vr, col)
            .is_some_and(vt100::Cell::is_wide_continuation)
        {
            col - 1
        } else {
            col
        }
    })
}

fn end_col_at(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    col: u16,
) -> u16 {
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        let (_, cols) = screen.size();
        let lead = if col > 0
            && screen
                .cell(vr, col)
                .is_some_and(vt100::Cell::is_wide_continuation)
        {
            col - 1
        } else {
            col
        };
        if screen.cell(vr, lead).is_some_and(vt100::Cell::is_wide) {
            (lead + 1).min(cols.saturating_sub(1))
        } else {
            lead
        }
    })
}

fn classify_cell(cell: Option<&vt100::Cell>) -> CharClass {
    let Some(cell) = cell else {
        return CharClass::Blank;
    };
    if !cell.has_contents() {
        return CharClass::Blank;
    }
    let s = cell.contents();
    if s.is_empty() || s.chars().all(char::is_whitespace) {
        CharClass::Blank
    } else if s.chars().any(|ch| ch.is_alphanumeric() || ch == '_') {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn cell_class_at(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    col: u16,
) -> CharClass {
    let lead = lead_col_at(parser, total_scrollback, abs_row, col);
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        classify_cell(screen.cell(vr, lead))
    })
}

fn word_span_at(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    col: u16,
) -> Option<(CellPos, CellPos)> {
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        let (_, cols) = screen.size();
        if cols == 0 {
            return None;
        }
        let lead_of = |c: u16| -> u16 {
            if c > 0
                && screen
                    .cell(vr, c)
                    .is_some_and(vt100::Cell::is_wide_continuation)
            {
                c - 1
            } else {
                c
            }
        };
        let end_of = |c: u16| -> u16 {
            let l = lead_of(c);
            if screen.cell(vr, l).is_some_and(vt100::Cell::is_wide) {
                (l + 1).min(cols.saturating_sub(1))
            } else {
                l
            }
        };

        let mut start = lead_of(col.min(cols.saturating_sub(1)));
        let class = classify_cell(screen.cell(vr, start));
        if class == CharClass::Blank {
            // Double-clicking trailing blank padding past the end of a line
            // should not highlight empty void; interior spaces between words may.
            let has_later_glyph = (start..cols)
                .any(|x| classify_cell(screen.cell(vr, lead_of(x))) != CharClass::Blank);
            if !has_later_glyph {
                return None;
            }
        }
        let mut end = end_of(start);
        while start > 0 && classify_cell(screen.cell(vr, lead_of(start - 1))) == class {
            start = lead_of(start - 1);
        }
        while end + 1 < cols && classify_cell(screen.cell(vr, lead_of(end + 1))) == class {
            end = end_of(end + 1);
        }
        Some((CellPos::new(abs_row, start), CellPos::new(abs_row, end)))
    })
}

fn line_span_at(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    rows: u16,
    cols: u16,
    abs_row: usize,
) -> (CellPos, CellPos) {
    let max_row = total_scrollback + usize::from(rows.saturating_sub(1));
    let mut start_row = abs_row.min(max_row);
    let mut end_row = start_row;

    while start_row > 0
        && with_abs_row(parser, total_scrollback, start_row - 1, |s, vr| {
            s.row_wrapped(vr)
        })
    {
        start_row -= 1;
    }
    while end_row < max_row
        && with_abs_row(parser, total_scrollback, end_row, |s, vr| s.row_wrapped(vr))
    {
        end_row += 1;
    }

    (
        CellPos::new(start_row, 0),
        CellPos::new(end_row, cols.saturating_sub(1)),
    )
}

fn first_non_blank_col(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    cols: u16,
) -> u16 {
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        (0..cols)
            .find(|&c| {
                screen.cell(vr, c).is_some_and(|cell| {
                    !cell.is_wide_continuation()
                        && cell.has_contents()
                        && !cell.contents().chars().all(char::is_whitespace)
                })
            })
            .unwrap_or(0)
    })
}

fn last_non_blank_col(
    parser: &mut vt100::Parser,
    total_scrollback: usize,
    abs_row: usize,
    cols: u16,
) -> u16 {
    with_abs_row(parser, total_scrollback, abs_row, |screen, vr| {
        (0..cols)
            .rev()
            .find(|&c| {
                screen.cell(vr, c).is_some_and(|cell| {
                    !cell.is_wide_continuation()
                        && cell.has_contents()
                        && !cell.contents().chars().all(char::is_whitespace)
                })
            })
            .unwrap_or_else(|| cols.saturating_sub(1))
    })
}

/// Extracts text between inclusive `start` and `end` across scrollback + screen.
pub fn extract_range_text(parser: &mut vt100::Parser, start: CellPos, end: CellPos) -> String {
    let (rows, cols) = parser.screen().size();
    if rows == 0 || cols == 0 || start > end {
        return String::new();
    }
    let total = parser_total_scrollback(parser);
    let max_row = total + usize::from(rows.saturating_sub(1));
    let s_row = start.row.min(max_row);
    let e_row = end.row.min(max_row);

    let mut logical_lines: Vec<String> = Vec::new();
    let mut current_line = String::new();

    for r in s_row..=e_row {
        let c_start = if r == s_row {
            start.col.min(cols.saturating_sub(1))
        } else {
            0
        };
        let c_end = if r == e_row {
            end.col.min(cols.saturating_sub(1))
        } else {
            cols.saturating_sub(1)
        };

        let (row_str, wrapped) = with_abs_row(parser, total, r, |screen, vr| {
            let mut text = String::new();
            let mut pending_spaces = 0usize;
            for c in c_start..=c_end {
                let Some(cell) = screen.cell(vr, c) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                if cell.has_contents() {
                    for _ in 0..pending_spaces {
                        text.push(' ');
                    }
                    pending_spaces = 0;
                    text.push_str(cell.contents());
                } else {
                    pending_spaces += 1;
                }
            }

            let last_non_space = (0..cols).rev().find(|&c| {
                screen.cell(vr, c).is_some_and(|cell| {
                    !cell.is_wide_continuation() && cell.has_contents() && cell.contents() != " "
                })
            });

            let is_wrapped = r < e_row && c_end + 1 >= cols && screen.row_wrapped(vr);
            if !is_wrapped {
                let trim_trailing =
                    r < e_row || last_non_space.is_none_or(|last_col| c_end >= last_col);
                if trim_trailing {
                    let trimmed_len = text.trim_end_matches(' ').len();
                    text.truncate(trimmed_len);
                }
            } else {
                for _ in 0..pending_spaces {
                    text.push(' ');
                }
            }
            (text, is_wrapped)
        });

        current_line.push_str(&row_str);
        if !wrapped {
            logical_lines.push(std::mem::take(&mut current_line));
        }
    }

    if !current_line.is_empty() {
        logical_lines.push(current_line);
    }

    while logical_lines.len() > 1
        && logical_lines
            .last()
            .is_some_and(|line| line.trim().is_empty())
    {
        logical_lines.pop();
    }
    if logical_lines.len() == 1 && logical_lines[0].trim().is_empty() && s_row != e_row {
        logical_lines.clear();
    }

    logical_lines.join("\n")
}

fn row_text_bounds(screen: &vt100::Screen, view_row: u16, width: u16) -> Option<(u16, u16)> {
    let mut first = None;
    let mut last = None;

    for col in 0..width {
        let Some(cell) = screen.cell(view_row, col) else {
            continue;
        };
        let is_visible_glyph = if cell.is_wide_continuation() {
            col > 0
                && screen.cell(view_row, col - 1).is_some_and(|lead| {
                    lead.is_wide()
                        && lead.has_contents()
                        && !lead.contents().chars().all(char::is_whitespace)
                })
        } else {
            cell.has_contents() && !cell.contents().chars().all(char::is_whitespace)
        };
        if is_visible_glyph {
            if first.is_none() {
                first = Some(col);
            }
            last = Some(col);
        }
    }

    first.zip(last)
}

fn render_range_highlight(
    screen: &vt100::Screen,
    total_scrollback: usize,
    scroll_offset: usize,
    start: CellPos,
    end: CellPos,
    inner: Rect,
    buf: &mut Buffer,
) {
    if inner.width == 0 || inner.height == 0 || start > end {
        return;
    }
    let offset = scroll_offset.min(total_scrollback);
    let top_abs = total_scrollback - offset;
    let hi_style = Style::default().fg(SELECTION_FG).bg(SELECTION_BG);

    for view_row in 0..inner.height {
        let abs_row = top_abs + usize::from(view_row);
        if abs_row < start.row || abs_row > end.row {
            continue;
        }
        let Some((first_text_col, last_text_col)) = row_text_bounds(screen, view_row, inner.width)
        else {
            continue;
        };
        let c_from = if abs_row == start.row { start.col } else { 0 };
        let c_to = if abs_row == end.row {
            end.col
        } else {
            inner.width.saturating_sub(1)
        };
        let hi_start = c_from.max(first_text_col);
        let hi_end = c_to.min(last_text_col).min(inner.width.saturating_sub(1));
        if hi_start > hi_end {
            continue;
        }
        for col in hi_start..=hi_end {
            buf[(inner.x + col, inner.y + view_row)].set_style(hi_style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(text: &str, rows: u16, cols: u16) -> vt100::Parser {
        let mut parser = vt100::Parser::new(rows, cols, SCROLLBACK_LINES);
        parser.process(text.as_bytes());
        parser
    }

    #[test]
    fn plain_click_without_drag_leaves_no_active_selection() {
        let mut parser = screen("hello world", 4, 20);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, 0, 2, 0, 1).unwrap();
        assert!(!sel.is_active());
        assert!(!sel.finish_drag());
        assert_eq!(sel.extract_text(&mut parser), "");
    }

    #[test]
    fn drag_from_blank_space_across_indented_lines_preserves_indentation_and_tabs() {
        let mut parser = screen("    fn main() {\r\n\tlet x = 1;\r\n    }\r\n", 5, 30);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, 0, 0, 0, 1).unwrap();
        sel.update_drag(&mut parser, 0, 25, 2);
        assert!(sel.finish_drag());
        assert_eq!(
            sel.extract_text(&mut parser),
            "    fn main() {\n        let x = 1;\n    }"
        );
    }

    #[test]
    fn selection_works_backwards_and_joins_soft_wrapped_lines() {
        // 10-column terminal where a 16-char token soft-wraps across rows 0 and 1.
        let mut parser = screen("0123456789abcdef\r\nnext", 4, 10);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, 0, 5, 1, 1).unwrap();
        sel.update_drag(&mut parser, 0, 0, 0);
        assert!(sel.finish_drag());
        assert_eq!(sel.extract_text(&mut parser), "0123456789abcdef");
    }

    #[test]
    fn double_click_and_word_drag_select_words_forward_and_backward() {
        let mut parser = screen("alpha beta_two gamma", 2, 30);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, 0, 8, 0, 2).unwrap();
        assert!(sel.is_active());
        assert_eq!(sel.extract_text(&mut parser), "beta_two");

        // Drag backward onto "alpha".
        sel.update_drag(&mut parser, 0, 2, 0);
        assert_eq!(sel.extract_text(&mut parser), "alpha beta_two");

        // Drag forward onto "gamma".
        sel.update_drag(&mut parser, 0, 17, 0);
        assert_eq!(sel.extract_text(&mut parser), "beta_two gamma");
    }

    #[test]
    fn triple_click_selects_full_logical_line() {
        let mut parser = screen("first line\r\n0123456789wrapped\r\nlast", 5, 10);
        let sel = PaneSelection::start_mouse(1, &mut parser, 0, 2, 1, 3).unwrap();
        assert_eq!(sel.extract_text(&mut parser), "0123456789wrapped");
    }

    #[test]
    fn selection_spans_scrollback_history_and_live_screen() {
        let mut parser = vt100::Parser::new(4, 20, SCROLLBACK_LINES);
        for i in 0..10 {
            parser.process(format!("row-{i:02}\r\n").as_bytes());
        }
        let total = parser_total_scrollback(&mut parser);
        assert!(total >= 6);

        // Scroll to the very top (`offset = total`) and start dragging at row-00.
        parser.screen_mut().set_scrollback(total);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, total, 0, 0, 1).unwrap();
        // Scroll back to bottom (`offset = 0`) and finish at row-03 (abs_row = 3).
        parser.screen_mut().set_scrollback(0);
        sel.update_drag(&mut parser, total - 3, 5, 0);
        assert!(sel.finish_drag());
        assert_eq!(
            sel.extract_text(&mut parser),
            "row-00\nrow-01\nrow-02\nrow-03"
        );
    }

    #[test]
    fn copy_mode_navigates_scrollback_and_copies_selection_or_screen() {
        let mut parser = screen("hello world\r\nsecond line\r\n\r\n", 4, 20);
        let mut cm = CopyMode::new(0, &mut parser, 0, None).unwrap();
        assert_eq!(cm.copy_text(), "hello world\nsecond line");

        // Jump to top (`g`), anchor (`Space`), jump to word end (`e`), yank (`y`).
        cm.handle_key(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE));
        assert_eq!(
            cm.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)),
            CopyAction::None
        );
        cm.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        assert_eq!(
            cm.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
            CopyAction::CopyAndExit
        );
        assert_eq!(cm.copy_text(), "hello");
    }

    #[test]
    fn highlight_only_covers_underlying_text_not_full_line_or_blank_rows() {
        // Row 0: prose with trailing printed spaces ("hi there     ")
        // Row 1: blank line with printed spaces ("      ")
        // Row 2: indented line ("  code();")
        let mut parser = screen("hi there     \r\n      \r\n  code();", 4, 20);
        let mut sel = PaneSelection::start_mouse(1, &mut parser, 0, 0, 0, 1).unwrap();
        sel.update_drag(&mut parser, 0, 19, 3);
        assert!(sel.finish_drag());

        let area = Rect::new(0, 0, 20, 4);
        let mut buf = Buffer::empty(area);
        PseudoTerminal::new(parser.screen()).render(area, &mut buf);
        sel.render_highlight(parser.screen(), 0, 0, area, &mut buf);

        let highlighted_cols = |row: u16| -> Vec<u16> {
            (0..20)
                .filter(|&col| buf[(col, row)].bg == SELECTION_BG)
                .collect()
        };

        // Row 0: "hi there" occupies cols 0..=7 (including interior space at col 2);
        // trailing spaces 8..20 must NOT be highlighted.
        assert_eq!(highlighted_cols(0), (0..=7).collect::<Vec<_>>());
        // Row 1: blank line must have zero highlighted cells.
        assert!(highlighted_cols(1).is_empty());
        // Row 2: "  code();" has glyphs at cols 2..=8; leading indent 0..2 and
        // trailing blanks 9..20 must NOT be highlighted.
        assert_eq!(highlighted_cols(2), (2..=8).collect::<Vec<_>>());
        // Row 3: empty bottom line (even with cursor) must have zero highlighted cells.
        assert!(highlighted_cols(3).is_empty());
    }
}
