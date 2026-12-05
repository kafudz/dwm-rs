use std::collections::VecDeque;

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::config;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub const fn packed(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | self.b as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Color {
    DefaultFg,
    DefaultBg,
    Indexed(u8),
    Rgb(Rgb),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnderlineStyle {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub underline_color: Option<Color>,
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: UnderlineStyle,
    pub overline: bool,
    pub blink: bool,
    pub reverse: bool,
    pub invisible: bool,
    pub strike: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            underline_color: None,
            bold: false,
            faint: false,
            italic: false,
            underline: UnderlineStyle::None,
            overline: false,
            blink: false,
            reverse: false,
            invisible: false,
            strike: false,
        }
    }
}

pub const MAX_COMBINING_MARKS_PER_CELL: usize = config::MAX_GRAPHEME_EXTENSIONS_PER_CELL;
const MAX_GRAPHEME_UTF8_BYTES: usize = (1 + MAX_COMBINING_MARKS_PER_CELL) * 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub style: Style,
    pub wide_dummy: bool,
    width: u8,
    cluster_tail: [char; MAX_COMBINING_MARKS_PER_CELL],
    cluster_len: u8,
}

impl Cell {
    pub fn new(ch: char, style: Style, wide_dummy: bool) -> Self {
        let width = if wide_dummy {
            0
        } else {
            UnicodeWidthChar::width(ch).unwrap_or(1).clamp(1, 2) as u8
        };
        Self {
            ch,
            style,
            wide_dummy,
            width,
            cluster_tail: ['\0'; MAX_COMBINING_MARKS_PER_CELL],
            cluster_len: 0,
        }
    }

    pub fn blank() -> Self {
        Self::new(' ', Style {
            fg: Color::DefaultFg,
            bg: Color::DefaultBg,
            underline_color: None,
            bold: false,
            faint: false,
            italic: false,
            underline: UnderlineStyle::None,
            overline: false,
            blink: false,
            reverse: false,
            invisible: false,
            strike: false,
        }, false)
    }

    /// Display width is stored on the lead cell so variation selectors and
    /// emoji presentation sequences can widen a grapheme after its base scalar.
    pub fn display_width(&self) -> usize {
        if self.wide_dummy { 0 } else { usize::from(self.width).clamp(1, 2) }
    }

    /// Scalars following the grapheme's base, kept inline and bounded.
    pub fn grapheme_tail(&self) -> &[char] {
        &self.cluster_tail[..usize::from(self.cluster_len).min(MAX_COMBINING_MARKS_PER_CELL)]
    }

    /// Compatibility accessor retained for existing consumers and tests.
    pub fn combining_marks(&self) -> &[char] {
        self.grapheme_tail()
    }

    fn push_grapheme_scalar(&mut self, scalar: char) -> bool {
        let index = usize::from(self.cluster_len);
        if index >= MAX_COMBINING_MARKS_PER_CELL {
            return false;
        }
        self.cluster_tail[index] = scalar;
        self.cluster_len += 1;
        true
    }

    fn cluster_with_scalar(&self, scalar: char) -> Option<([u8; MAX_GRAPHEME_UTF8_BYTES], usize)> {
        if usize::from(self.cluster_len) >= MAX_COMBINING_MARKS_PER_CELL {
            return None;
        }
        let mut bytes = [0_u8; MAX_GRAPHEME_UTF8_BYTES];
        let mut len = 0_usize;
        if !append_utf8_scalar(&mut bytes, &mut len, self.ch) {
            return None;
        }
        for &part in self.grapheme_tail() {
            if !append_utf8_scalar(&mut bytes, &mut len, part) {
                return None;
            }
        }
        if !append_utf8_scalar(&mut bytes, &mut len, scalar) {
            return None;
        }
        let text = std::str::from_utf8(&bytes[..len]).ok()?;
        (text.graphemes(true).count() == 1).then_some((bytes, len))
    }
}

fn append_utf8_scalar(
    output: &mut [u8; MAX_GRAPHEME_UTF8_BYTES],
    len: &mut usize,
    scalar: char,
) -> bool {
    let mut encoded = [0_u8; 4];
    let bytes = scalar.encode_utf8(&mut encoded).as_bytes();
    let Some(end) = len.checked_add(bytes.len()) else { return false; };
    if end > output.len() {
        return false;
    }
    output[*len..end].copy_from_slice(bytes);
    *len = end;
    true
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CursorShape {
    #[default]
    Block,
    Underline,
    Bar,
}

#[derive(Clone, Debug)]
struct Screen {
    lines: Vec<Vec<Cell>>,
    col: usize,
    row: usize,
    saved_col: usize,
    saved_row: usize,
    scroll_top: usize,
    scroll_bottom: usize,
    wrap_pending: bool,
    tab_stops: Vec<bool>,
}

impl Screen {
    fn new(cols: usize, rows: usize) -> Self {
        let mut tab_stops = vec![false; cols];
        for col in (config::TAB_WIDTH..cols).step_by(config::TAB_WIDTH) {
            tab_stops[col] = true;
        }
        Self {
            lines: vec![vec![Cell::blank(); cols]; rows],
            col: 0,
            row: 0,
            saved_col: 0,
            saved_row: 0,
            scroll_top: 0,
            scroll_bottom: rows.saturating_sub(1),
            wrap_pending: false,
            tab_stops,
        }
    }

    fn resize(&mut self, cols: usize, rows: usize) {
        for line in &mut self.lines {
            line.resize(cols, Cell::blank());
            normalize_wide_cells(line, Cell::blank());
        }
        self.lines.truncate(rows);
        while self.lines.len() < rows {
            self.lines.push(vec![Cell::blank(); cols]);
        }
        let old_tab_len = self.tab_stops.len();
        self.tab_stops.resize(cols, false);
        for (col, stop) in self.tab_stops.iter_mut().enumerate().skip(old_tab_len) {
            if col > 0 && col % config::TAB_WIDTH == 0 {
                *stop = true;
            }
        }
        self.col = self.col.min(cols.saturating_sub(1));
        self.row = self.row.min(rows.saturating_sub(1));
        self.saved_col = self.saved_col.min(cols.saturating_sub(1));
        self.saved_row = self.saved_row.min(rows.saturating_sub(1));
        self.scroll_top = 0;
        self.scroll_bottom = rows.saturating_sub(1);
        self.wrap_pending = false;
    }
}

/// Xterm mouse tracking modes supported by the terminal frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MouseTracking {
    #[default]
    Disabled,
    X10,
    Normal,
    ButtonEvent,
    AnyEvent,
}

/// Clipboard selection addressed by OSC 52.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipboardSelection {
    Clipboard,
    Primary,
}

/// Bounded clipboard work requested by a child process through OSC 52.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardRequest {
    Set { selection: ClipboardSelection, text: String },
    Get { selection: ClipboardSelection },
}

/// A linear text selection in viewport-relative (column, row) coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub anchor: (usize, usize),
    pub active: (usize, usize),
}

impl Selection {
    pub const fn new(anchor: (usize, usize), active: (usize, usize)) -> Self {
        Self { anchor, active }
    }

    /// Returns normalized inclusive bounds as ((start_row, start_col), (end_row, end_col)).
    pub fn bounds(self) -> ((usize, usize), (usize, usize)) {
        let anchor = (self.anchor.1, self.anchor.0);
        let active = (self.active.1, self.active.0);
        if anchor <= active {
            (anchor, active)
        } else {
            (active, anchor)
        }
    }

    pub fn contains(self, row: usize, col: usize) -> bool {
        let (start, end) = self.bounds();
        let point = (row, col);
        point >= (start.0, start.1) && point <= (end.0, end.1)
    }
}

#[derive(Clone, Debug)]
pub struct Terminal {
    cols: usize,
    rows: usize,
    primary: Screen,
    alternate: Option<Screen>,
    use_alternate: bool,
    history: VecDeque<Vec<Cell>>,
    style: Style,
    saved_style: Style,
    title: String,
    cursor_visible: bool,
    cursor_shape: CursorShape,
    cursor_blinking: bool,
    app_cursor_keys: bool,
    origin_mode: bool,
    auto_wrap: bool,
    mouse_tracking: MouseTracking,
    mouse_sgr: bool,
    bracketed_paste: bool,
    view_offset: usize,
    responses: Vec<Vec<u8>>,
    response_bytes: usize,
    clipboard_requests: VecDeque<ClipboardRequest>,
}

impl Terminal {
    pub fn new(cols: usize, rows: usize) -> Self {
        let cols = cols.clamp(2, config::MAX_COLS);
        let rows = rows.clamp(2, config::MAX_ROWS);
        Self {
            cols,
            rows,
            primary: Screen::new(cols, rows),
            alternate: None,
            use_alternate: false,
            history: VecDeque::with_capacity(config::MAX_SCROLLBACK.min(1024)),
            style: Style::default(),
            saved_style: Style::default(),
            title: config::APP_NAME.to_owned(),
            cursor_visible: true,
            cursor_shape: CursorShape::Block,
            cursor_blinking: true,
            app_cursor_keys: false,
            origin_mode: false,
            auto_wrap: true,
            mouse_tracking: MouseTracking::Disabled,
            mouse_sgr: false,
            bracketed_paste: false,
            view_offset: 0,
            responses: Vec::new(),
            response_bytes: 0,
            clipboard_requests: VecDeque::with_capacity(config::MAX_CLIPBOARD_REQUESTS),
        }
    }

    pub fn cols(&self) -> usize { self.cols }
    pub fn rows(&self) -> usize { self.rows }
    pub fn title(&self) -> &str { &self.title }
    pub fn cursor_visible(&self) -> bool { self.cursor_visible }
    pub fn cursor_shape(&self) -> CursorShape { self.cursor_shape }
    pub fn cursor_blinking(&self) -> bool { self.cursor_blinking }
    pub fn app_cursor_keys(&self) -> bool { self.app_cursor_keys }
    pub fn mouse_tracking(&self) -> MouseTracking { self.mouse_tracking }
    pub fn bracketed_paste(&self) -> bool { self.bracketed_paste }
    pub fn view_offset(&self) -> usize { self.view_offset }

    /// Returns a row from the current viewport, including bounded scrollback.
    /// The active alternate screen never exposes primary-screen history.
    pub fn display_line(&self, row: usize) -> Option<&[Cell]> {
        if row >= self.rows { return None; }
        if self.view_offset == 0 {
            return self.line(row);
        }
        if self.use_alternate {
            return self.line(row);
        }
        let history_start = self.history.len().saturating_sub(self.view_offset);
        let index = history_start.saturating_add(row);
        if index < self.history.len() {
            self.history.get(index).map(Vec::as_slice)
        } else {
            self.primary.lines.get(index - self.history.len()).map(Vec::as_slice)
        }
    }

    /// Returns true when the currently displayed viewport contains blinking text.
    /// The caller uses this only to decide whether an event-driven timer is needed.
    pub fn has_visible_blinking_text(&self) -> bool {
        (0..self.rows).any(|row| {
            self.display_line(row).is_some_and(|line| {
                line.iter().any(|cell| {
                    !cell.wide_dummy && cell.style.blink && !cell.style.invisible
                })
            })
        })
    }

    /// Extracts selected text from the currently displayed viewport.
    /// Wide-character continuation cells are omitted and inter-row trailing
    /// blanks are trimmed, matching common terminal selection behavior.
    pub fn selection_text(&self, selection: Selection) -> String {
        let (start, end) = selection.bounds();
        let start_row = start.0.min(self.rows.saturating_sub(1));
        let end_row = end.0.min(self.rows.saturating_sub(1));
        let start_col = start.1.min(self.cols.saturating_sub(1));
        let end_col = end.1.min(self.cols.saturating_sub(1));
        let mut output = String::new();

        for row in start_row..=end_row {
            let Some(line) = self.display_line(row) else { continue; };
            let mut first = if row == start_row { start_col } else { 0 };
            let last = if row == end_row { end_col } else { self.cols - 1 };

            if line.get(first).map(|cell| cell.wide_dummy).unwrap_or(false) {
                first = first.saturating_sub(1);
            }

            if first <= last {
                let mut row_text = String::new();
                for col in first..=last {
                    if let Some(cell) = line.get(col) {
                        if !cell.wide_dummy {
                            row_text.push(cell.ch);
                            row_text.extend(cell.combining_marks().iter().copied());
                        }
                    }
                }
                if row < end_row || (start_col == 0 && end_col == self.cols.saturating_sub(1)) {
                    while row_text.ends_with(' ') { row_text.pop(); }
                }
                output.push_str(&row_text);
            }
            if row < end_row { output.push('\n'); }
        }
        output
    }

    /// Returns the inclusive word-like run containing a viewport cell.
    /// Alphanumeric/underscore, whitespace, and punctuation runs are distinct.
    pub fn word_bounds(&self, point: (usize, usize)) -> ((usize, usize), (usize, usize)) {
        let row = point.1.min(self.rows.saturating_sub(1));
        let Some(line) = self.display_line(row) else {
            return ((point.0.min(self.cols.saturating_sub(1)), row),
                    (point.0.min(self.cols.saturating_sub(1)), row));
        };
        let mut col = point.0.min(self.cols.saturating_sub(1));
        if line.get(col).map(|cell| cell.wide_dummy).unwrap_or(false) {
            col = col.saturating_sub(1);
        }
        let class = word_class(line.get(col).map(|cell| cell.ch).unwrap_or(' '));
        let mut first = col;
        let mut last = col;

        while first > 0 && word_class_at(line, first - 1) == class {
            first -= 1;
            if line.get(first).map(|cell| cell.wide_dummy).unwrap_or(false) {
                first = first.saturating_sub(1);
            }
        }
        while last + 1 < self.cols && word_class_at(line, last + 1) == class {
            last += 1;
            if line.get(last).map(|cell| cell.wide_dummy).unwrap_or(false)
                && last + 1 < self.cols
                && line.get(last + 1).map(|cell| cell.wide_dummy).unwrap_or(false)
            {
                last += 1;
            }
        }
        ((first, row), (last, row))
    }

    pub fn request_clipboard_set(&mut self, selection: ClipboardSelection, text: String) {
        if self.clipboard_requests.len() < config::MAX_CLIPBOARD_REQUESTS {
            self.clipboard_requests.push_back(ClipboardRequest::Set { selection, text });
        }
    }

    pub fn request_clipboard_get(&mut self, selection: ClipboardSelection) {
        if self.clipboard_requests.len() < config::MAX_CLIPBOARD_REQUESTS {
            self.clipboard_requests.push_back(ClipboardRequest::Get { selection });
        }
    }

    pub fn take_clipboard_requests(&mut self) -> Vec<ClipboardRequest> {
        self.clipboard_requests.drain(..).collect()
    }

    /// Scrolls the viewport by line count. Positive values move into history;
    /// negative values move toward the live bottom of the terminal.
    pub fn scroll_view(&mut self, lines: isize) -> bool {
        if self.use_alternate || self.history.is_empty() || lines == 0 { return false; }
        let old = self.view_offset;
        self.view_offset = self.view_offset
            .saturating_add_signed(lines)
            .min(self.history.len());
        self.view_offset != old
    }

    pub fn scroll_to_bottom(&mut self) -> bool {
        let changed = self.view_offset != 0;
        self.view_offset = 0;
        changed
    }

    pub fn report_mouse(
        &self,
        code: u8,
        col: usize,
        row: usize,
        release: bool,
        motion: bool,
    ) -> Option<Vec<u8>> {
        if self.mouse_tracking == MouseTracking::Disabled { return None; }
        let code = if motion { code | 32 } else { code };
        if self.mouse_sgr {
            let final_byte = if release { b'm' } else { b'M' };
            Some(
                format!(
                    "\x1b[<{};{};{}{}",
                    code,
                    col.saturating_add(1),
                    row.saturating_add(1),
                    final_byte as char,
                )
                .into_bytes(),
            )
        } else {
            let legacy_code = if release { 3 | (code & 0x1c) } else { code };
            Some(vec![
                0x1b, b'[', b'M',
                legacy_code.saturating_add(32),
                col.min(222) as u8 + 33,
                row.min(222) as u8 + 33,
            ])
        }
    }

    fn screen(&self) -> &Screen {
        if self.use_alternate { self.alternate.as_ref().unwrap_or(&self.primary) } else { &self.primary }
    }

    fn screen_mut(&mut self) -> &mut Screen {
        if self.use_alternate {
            self.alternate.as_mut().unwrap_or(&mut self.primary)
        } else {
            &mut self.primary
        }
    }

    pub fn line(&self, row: usize) -> Option<&[Cell]> {
        self.screen().lines.get(row).map(Vec::as_slice)
    }

    pub fn cursor(&self) -> (usize, usize) {
        let screen = self.screen();
        (screen.col, screen.row)
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        let cols = cols.clamp(2, config::MAX_COLS);
        let rows = rows.clamp(2, config::MAX_ROWS);
        if cols == self.cols && rows == self.rows { return; }
        self.cols = cols;
        self.rows = rows;
        self.primary.resize(cols, rows);
        if let Some(alt) = self.alternate.as_mut() { alt.resize(cols, rows); }
        let history_limit = Self::history_limit_for_cols(cols);
        while self.history.len() > history_limit { self.history.pop_front(); }
        for line in &mut self.history {
            line.resize(cols, Cell::blank());
            normalize_wide_cells(line, Cell::blank());
        }
        self.view_offset = self.view_offset.min(self.history.len());
    }

    pub fn put_char(&mut self, ch: char) {
        if self.try_extend_grapheme_scalar(ch) {
            return;
        }
        let requested_width = match UnicodeWidthChar::width(ch) {
            Some(0) => {
                self.put_combining_mark(ch);
                return;
            }
            Some(w) => w.clamp(1, 2),
            None => 1,
        };
        let cols = self.cols;
        let auto_wrap = self.auto_wrap;
        let mut do_wrap = false;
        let width;
        {
            let screen = self.screen_mut();
            if auto_wrap && screen.wrap_pending {
                screen.wrap_pending = false;
                screen.col = 0;
                do_wrap = true;
            }
            width = if !auto_wrap && screen.col.saturating_add(requested_width) > cols {
                1
            } else {
                requested_width
            };
            if auto_wrap && !do_wrap && screen.col.saturating_add(width) > cols {
                screen.col = 0;
                do_wrap = true;
            }
        }
        if do_wrap { self.linefeed(); }

        let style = self.style;
        let screen = self.screen_mut();
        let row = screen.row;
        let col = screen.col.min(cols - 1);

        // FIX: clamp effective width to remaining columns so a width-2
        // character at the last column never creates an orphan lead cell
        // without its wide_dummy partner.
        let effective_width = width.min(cols.saturating_sub(col));

        if let Some(line) = screen.lines.get_mut(row) {
            let blank = Cell::new(' ', erase_style(style), false);
            clear_wide_pair_at(line, col, blank);
            if effective_width == 2 && col + 1 < cols {
                clear_wide_pair_at(line, col + 1, blank);
            }
            if let Some(cell) = line.get_mut(col) {
                let rendered_ch = if effective_width < requested_width { '\u{fffd}' } else { ch };
                *cell = Cell::new(rendered_ch, style, false);
            }
            if effective_width == 2 && col + 1 < cols {
                if let Some(cell) = line.get_mut(col + 1) {
                    *cell = Cell::new(' ', style, true);
                }
            }
        }

        if auto_wrap && col + effective_width >= cols {
            screen.col = cols - 1;
            screen.wrap_pending = true;
        } else {
            screen.col = (col + effective_width).min(cols - 1);
            screen.wrap_pending = false;
        }
    }

    /// Append a scalar when Unicode grapheme segmentation says it belongs to
    /// the previously printed cell. The temporary UTF-8 buffer is stack-backed,
    /// so this hot path performs no per-character heap allocation.
    fn try_extend_grapheme_scalar(&mut self, scalar: char) -> bool {
        // ASCII printable characters cannot extend the previous grapheme; this
        // keeps the overwhelmingly common ASCII output path allocation- and
        // segmentation-free.
        if scalar.is_ascii() {
            return false;
        }
        let auto_wrap = self.auto_wrap;
        let cols = self.cols;
        // At the left margin there is no preceding printed cell. Preserve the
        // dotted-circle behavior for leading combining/format scalars.
        if !self.screen().wrap_pending && self.screen().col == 0
            && UnicodeWidthChar::width(scalar) == Some(0)
        {
            return false;
        }

        let (row, col) = {
            let screen = self.screen();
            // wrap_pending is only set when auto_wrap is true (see put_char).
            // This invariant keeps the branch below correct.
            debug_assert!(!screen.wrap_pending || auto_wrap);
            let at_right_margin_without_wrap = !auto_wrap && screen.col == cols.saturating_sub(1);
            let mut col = if screen.wrap_pending || at_right_margin_without_wrap {
                screen.col
            } else {
                screen.col.saturating_sub(1)
            };
            let Some(line) = screen.lines.get(screen.row) else { return false; };
            if line.get(col).is_some_and(|cell| cell.wide_dummy) {
                col = col.saturating_sub(1);
            }
            if line.get(col).is_none_or(|cell| cell.wide_dummy) {
                return false;
            }
            (screen.row, col)
        };

        let (bytes, len, old_width) = {
            let Some(cell) = self.screen().lines.get(row).and_then(|line| line.get(col)) else {
                return false;
            };
            let Some((bytes, len)) = cell.cluster_with_scalar(scalar) else {
                return false;
            };
            (bytes, len, cell.display_width())
        };

        let Ok(cluster) = std::str::from_utf8(&bytes[..len]) else { return false; };
        let requested_width = UnicodeWidthStr::width(cluster).clamp(1, 2);
        let mut new_width = old_width.max(requested_width);
        let fallback_style = self.style;
        let screen = self.screen_mut();
        let cursor_col = screen.col;
        let wrap_pending = screen.wrap_pending;

        let can_expand = new_width > old_width
            && col.saturating_add(1) < cols
            && !wrap_pending
            && cursor_col == col.saturating_add(old_width);

        if new_width > old_width && !can_expand {
            // Do not steal an unrelated cell or create a wide glyph beyond the
            // right margin. Preserve the complete grapheme as a one-cell cluster.
            new_width = old_width;
        }

        {
            let Some(line) = screen.lines.get_mut(row) else { return false; };
            let style = line.get(col).map(|cell| cell.style).unwrap_or(fallback_style);
            if can_expand {
                clear_wide_pair_at(line, col + 1, Cell::new(' ', erase_style(style), false));
            }
            let Some(cell) = line.get_mut(col) else { return false; };
            if !cell.push_grapheme_scalar(scalar) {
                return false;
            }
            cell.width = new_width as u8;
            if can_expand {
                if let Some(dummy) = line.get_mut(col + 1) {
                    *dummy = Cell::new(' ', style, true);
                }
            }
        }

        if can_expand {
            if auto_wrap && col.saturating_add(new_width) >= cols {
                screen.col = cols.saturating_sub(1);
                screen.wrap_pending = true;
            } else {
                screen.col = col.saturating_add(new_width).min(cols.saturating_sub(1));
                screen.wrap_pending = false;
            }
        }
        true
    }

    fn put_combining_mark(&mut self, mark: char) {
        let needs_dotted_circle = {
            let screen = self.screen();
            !screen.wrap_pending && screen.col == 0
        };
        if needs_dotted_circle {
            self.put_char('\u{25cc}');
        }
        let auto_wrap = self.auto_wrap;
        let cols = self.cols;
        let screen = self.screen_mut();
        let row = screen.row;
        let at_right_margin_without_wrap = !auto_wrap && screen.col == cols.saturating_sub(1);
        let mut col = if screen.wrap_pending || at_right_margin_without_wrap {
            screen.col
        } else {
            screen.col.saturating_sub(1)
        };
        if let Some(line) = screen.lines.get(row) {
            if line.get(col).map(|cell| cell.wide_dummy).unwrap_or(false) {
                col = col.saturating_sub(1);
            }
        }
        if let Some(cell) = screen.lines.get_mut(row).and_then(|line| line.get_mut(col)) {
            let _ = cell.push_grapheme_scalar(mark);
        }
    }

    pub fn carriage_return(&mut self) {
        let screen = self.screen_mut();
        screen.col = 0;
        screen.wrap_pending = false;
    }

    // FIX: replaced direct indexing `screen.lines[screen.row][screen.col]`
    // with safe `.get()` to prevent a potential panic if internal state is
    // ever inconsistent (e.g. after a resize race in a future refactor).
    pub fn backspace(&mut self) {
        let screen = self.screen_mut();
        screen.col = screen.col.saturating_sub(1);
        let is_wide_dummy = screen.lines.get(screen.row)
            .and_then(|line| line.get(screen.col))
            .map(|cell| cell.wide_dummy)
            .unwrap_or(false);
        if is_wide_dummy {
            screen.col = screen.col.saturating_sub(1);
        }
        screen.wrap_pending = false;
    }

    pub fn tab(&mut self) {
        let cols = self.cols;
        let screen = self.screen_mut();
        let next = (screen.col.saturating_add(1)..cols)
            .find(|&col| screen.tab_stops.get(col).copied().unwrap_or(false))
            .unwrap_or(cols - 1);
        screen.col = next;
        screen.wrap_pending = false;
    }

    pub fn back_tab(&mut self) {
        let screen = self.screen_mut();
        let previous = (0..screen.col)
            .rev()
            .find(|&col| screen.tab_stops.get(col).copied().unwrap_or(false))
            .unwrap_or(0);
        screen.col = previous;
        screen.wrap_pending = false;
    }

    pub fn set_tab_stop(&mut self) {
        let col = self.screen().col;
        if let Some(stop) = self.screen_mut().tab_stops.get_mut(col) {
            *stop = true;
        }
    }

    pub fn clear_tab_stops(&mut self, mode: u16) {
        let col = self.screen().col;
        let screen = self.screen_mut();
        match mode {
            0 => {
                if let Some(stop) = screen.tab_stops.get_mut(col) { *stop = false; }
            }
            3 => screen.tab_stops.fill(false),
            _ => {}
        }
    }

    pub fn linefeed(&mut self) {
        let row = self.screen().row;
        let (top, bottom) = {
            let screen = self.screen();
            (screen.scroll_top, screen.scroll_bottom)
        };
        if row == bottom {
            self.scroll_up(top, bottom, 1);
        } else {
            let rows = self.rows;
            let screen = self.screen_mut();
            screen.row = (screen.row + 1).min(rows - 1);
        }
        self.screen_mut().wrap_pending = false;
    }

    pub fn reverse_index(&mut self) {
        let row = self.screen().row;
        let (top, bottom) = {
            let screen = self.screen();
            (screen.scroll_top, screen.scroll_bottom)
        };
        if row == top {
            self.scroll_down(top, bottom, 1);
        } else {
            let screen = self.screen_mut();
            screen.row = screen.row.saturating_sub(1);
        }
        self.screen_mut().wrap_pending = false;
    }

    fn history_limit_for_cols(cols: usize) -> usize {
        config::MAX_SCROLLBACK
            .min(config::MAX_SCROLLBACK_CELLS / cols.max(1))
    }

    fn scroll_up(&mut self, top: usize, bottom: usize, count: usize) {
        let count = count.max(1).min(bottom.saturating_sub(top) + 1);
        let cols = self.cols;
        let save_history = !self.use_alternate && top == 0 && bottom + 1 == self.rows;
        let blank = Cell::new(' ', erase_style(self.style), false);
        for _ in 0..count {
            let removed = {
                let screen = self.screen_mut();
                let mut removed = screen.lines.remove(top);
                if save_history {
                    screen.lines.insert(bottom, vec![blank; cols]);
                    Some(removed)
                } else {
                    // Recycle the allocation instead of freeing one row and
                    // allocating another for every scrolled line.
                    removed.clear();
                    removed.resize(cols, blank);
                    screen.lines.insert(bottom, removed);
                    None
                }
            };
            if let Some(removed) = removed {
                if self.view_offset > 0 {
                    self.view_offset = self.view_offset.saturating_add(1);
                }
                self.history.push_back(removed);
                let history_limit = Self::history_limit_for_cols(cols);
                while self.history.len() > history_limit { self.history.pop_front(); }
                self.view_offset = self.view_offset.min(self.history.len());
            }
        }
    }

    fn scroll_down(&mut self, top: usize, bottom: usize, count: usize) {
        let count = count.max(1).min(bottom.saturating_sub(top) + 1);
        let cols = self.cols;
        let blank = Cell::new(' ', erase_style(self.style), false);
        for _ in 0..count {
            let screen = self.screen_mut();
            let mut recycled = screen.lines.remove(bottom);
            recycled.clear();
            recycled.resize(cols, blank);
            screen.lines.insert(top, recycled);
        }
    }

    pub fn move_cursor(&mut self, row: usize, col: usize) {
        let rows = self.rows;
        let cols = self.cols;
        let screen = self.screen_mut();
        screen.row = row.min(rows - 1);
        screen.col = col.min(cols - 1);
        screen.wrap_pending = false;
    }

    pub fn move_cursor_relative(&mut self, dr: isize, dc: isize) {
        let rows = self.rows;
        let cols = self.cols;
        let origin_mode = self.origin_mode;
        let screen = self.screen_mut();
        let min_row = if origin_mode { screen.scroll_top } else { 0 };
        let max_row = if origin_mode { screen.scroll_bottom } else { rows - 1 };
        screen.row = screen.row.saturating_add_signed(dr).clamp(min_row, max_row);
        screen.col = screen.col.saturating_add_signed(dc).min(cols - 1);
        screen.wrap_pending = false;
    }

    fn position_cursor(&mut self, row: usize, col: usize) {
        let rows = self.rows;
        let origin_mode = self.origin_mode;
        let (top, bottom) = {
            let screen = self.screen();
            (screen.scroll_top, screen.scroll_bottom)
        };
        let actual_row = if origin_mode {
            row.saturating_add(top).min(bottom)
        } else {
            row.min(rows - 1)
        };
        self.move_cursor(actual_row, col);
    }

    pub fn set_scroll_region(&mut self, top: usize, bottom: usize) {
        let rows = self.rows;
        let origin_mode = self.origin_mode;
        let screen = self.screen_mut();
        let top = top.min(rows - 1);
        let bottom = bottom.min(rows - 1);
        if top < bottom {
            screen.scroll_top = top;
            screen.scroll_bottom = bottom;
        } else {
            screen.scroll_top = 0;
            screen.scroll_bottom = rows - 1;
        }
        screen.row = if origin_mode { screen.scroll_top } else { 0 };
        screen.col = 0;
        screen.wrap_pending = false;
    }

    fn clear_cell_range(&mut self, row: usize, start: usize, end: usize) {
        let cols = self.cols;
        let blank = Cell::new(' ', erase_style(self.style), false);
        if let Some(line) = self.screen_mut().lines.get_mut(row) {
            let start = start.min(cols).min(line.len());
            let end = end.min(cols).min(line.len());
            if start >= end { return; }
            line[start..end].fill(blank);
            // Only the edges of the erased range can split a wide pair.
            repair_wide_edges(line, start, end, blank);
        }
    }

    pub fn erase_line(&mut self, mode: u16) {
        let (row, col) = self.cursor();
        match mode {
            0 => self.clear_cell_range(row, col, self.cols),
            1 => self.clear_cell_range(row, 0, col + 1),
            2 => self.clear_cell_range(row, 0, self.cols),
            _ => {}
        }
    }

    pub fn erase_display(&mut self, mode: u16) {
        let (row, col) = self.cursor();
        match mode {
            0 => {
                self.clear_cell_range(row, col, self.cols);
                for y in row + 1..self.rows { self.clear_cell_range(y, 0, self.cols); }
            }
            1 => {
                for y in 0..row { self.clear_cell_range(y, 0, self.cols); }
                self.clear_cell_range(row, 0, col + 1);
            }
            2 => for y in 0..self.rows { self.clear_cell_range(y, 0, self.cols); },
            3 => {
                self.history.clear();
                self.view_offset = 0;
            },
            _ => {}
        }
    }

    pub fn insert_chars(&mut self, count: usize) {
        let (row, col) = self.cursor();
        let cols = self.cols;
        let count = count.max(1).min(cols.saturating_sub(col));
        if count == 0 { return; }
        let blank = Cell::new(' ', erase_style(self.style), false);
        if let Some(line) = self.screen_mut().lines.get_mut(row) {
            let len = line.len().min(cols);
            if col >= len { return; }
            let count = count.min(len - col);
            // O(n) in-place shift; the previous per-cell Vec::insert was
            // O(n * count) and shifted the whole row once per inserted cell.
            line[col..len].rotate_right(count);
            line[col..col + count].fill(blank);
            normalize_wide_cells(line, blank);
        }
        self.screen_mut().wrap_pending = false;
    }

    pub fn delete_chars(&mut self, count: usize) {
        let (row, col) = self.cursor();
        let cols = self.cols;
        let count = count.max(1).min(cols.saturating_sub(col));
        if count == 0 { return; }
        let blank = Cell::new(' ', erase_style(self.style), false);
        if let Some(line) = self.screen_mut().lines.get_mut(row) {
            let len = line.len().min(cols);
            if col >= len { return; }
            let count = count.min(len - col);
            // Shift the tail left in place and blank the vacated right edge.
            line[col..len].rotate_left(count);
            line[len - count..len].fill(blank);
            normalize_wide_cells(line, blank);
        }
        self.screen_mut().wrap_pending = false;
    }

    pub fn erase_chars(&mut self, count: usize) {
        let (row, col) = self.cursor();
        self.clear_cell_range(row, col, col.saturating_add(count.max(1)));
    }

    pub fn insert_lines(&mut self, count: usize) {
        let (row, _) = self.cursor();
        let bottom = self.screen().scroll_bottom;
        if row <= bottom { self.scroll_down(row, bottom, count); }
    }

    pub fn delete_lines(&mut self, count: usize) {
        let (row, _) = self.cursor();
        let bottom = self.screen().scroll_bottom;
        if row <= bottom { self.scroll_up(row, bottom, count); }
    }

    pub fn save_cursor(&mut self) {
        let style = self.style;
        {
            let screen = self.screen_mut();
            screen.saved_col = screen.col;
            screen.saved_row = screen.row;
        }
        self.saved_style = style;
    }

    pub fn restore_cursor(&mut self) {
        let rows = self.rows;
        let cols = self.cols;
        let style = self.saved_style;
        {
            let screen = self.screen_mut();
            screen.col = screen.saved_col.min(cols - 1);
            screen.row = screen.saved_row.min(rows - 1);
            screen.wrap_pending = false;
        }
        self.style = style;
    }

    pub fn set_alternate_screen(&mut self, enabled: bool) {
        if enabled { self.view_offset = 0; }
        if enabled && !self.use_alternate {
            if self.alternate.is_none() {
                self.alternate = Some(Screen::new(self.cols, self.rows));
            }
            self.use_alternate = true;
        } else if !enabled && self.use_alternate {
            self.use_alternate = false;
        }
    }

    pub fn set_mode(&mut self, private: bool, mode: u16, enabled: bool) {
        if !private { return; }
        match mode {
            1 => self.app_cursor_keys = enabled,
            6 => {
                self.origin_mode = enabled;
                let home_row = if enabled { self.screen().scroll_top } else { 0 };
                self.move_cursor(home_row, 0);
            },
            7 => {
                self.auto_wrap = enabled;
                if !enabled { self.screen_mut().wrap_pending = false; }
            },
            9 => {
                if enabled {
                    self.mouse_tracking = MouseTracking::X10;
                } else if self.mouse_tracking == MouseTracking::X10 {
                    self.mouse_tracking = MouseTracking::Disabled;
                }
            }
            25 => self.cursor_visible = enabled,
            1000 => self.set_mouse_tracking(MouseTracking::Normal, enabled),
            1002 => self.set_mouse_tracking(MouseTracking::ButtonEvent, enabled),
            1003 => self.set_mouse_tracking(MouseTracking::AnyEvent, enabled),
            1006 => self.mouse_sgr = enabled,
            2004 => self.bracketed_paste = enabled,
            47 => self.set_alternate_screen(enabled),
            1047 => {
                if enabled && !self.use_alternate {
                    self.view_offset = 0;
                    self.alternate = Some(Screen::new(self.cols, self.rows));
                    self.use_alternate = true;
                } else if !enabled && self.use_alternate {
                    self.use_alternate = false;
                    self.alternate = None;
                }
            },
            1048 => {
                if enabled { self.save_cursor(); } else { self.restore_cursor(); }
            },
            1049 => {
                if enabled && !self.use_alternate {
                    self.view_offset = 0;
                    self.save_cursor();
                    self.alternate = Some(Screen::new(self.cols, self.rows));
                    self.use_alternate = true;
                } else if !enabled && self.use_alternate {
                    self.use_alternate = false;
                    self.alternate = None;
                    self.restore_cursor();
                }
            },
            _ => {}
        }
    }

    fn set_cursor_style(&mut self, style: u16) {
        match style {
            0 | 1 => { self.cursor_shape = CursorShape::Block; self.cursor_blinking = true; }
            2 => { self.cursor_shape = CursorShape::Block; self.cursor_blinking = false; }
            3 => { self.cursor_shape = CursorShape::Underline; self.cursor_blinking = true; }
            4 => { self.cursor_shape = CursorShape::Underline; self.cursor_blinking = false; }
            5 => { self.cursor_shape = CursorShape::Bar; self.cursor_blinking = true; }
            6 => { self.cursor_shape = CursorShape::Bar; self.cursor_blinking = false; }
            _ => {}
        }
    }

    fn set_mouse_tracking(&mut self, mode: MouseTracking, enabled: bool) {
        if enabled {
            self.mouse_tracking = mode;
        } else if self.mouse_tracking == mode {
            self.mouse_tracking = MouseTracking::Disabled;
        }
    }

    pub fn set_title(&mut self, title: &str) {
        let cleaned: String = title.chars().filter(|c| !c.is_control()).take(256).collect();
        if !cleaned.is_empty() { self.title = cleaned; }
    }

    pub fn push_response(&mut self, response: &[u8]) {
        if response.len() <= 128
            && self.response_bytes.saturating_add(response.len()) <= config::MAX_RESPONSE_BYTES
        {
            self.responses.push(response.to_vec());
            self.response_bytes += response.len();
        }
    }

    pub fn take_responses(&mut self) -> Vec<Vec<u8>> {
        self.response_bytes = 0;
        std::mem::take(&mut self.responses)
    }

    pub fn reset(&mut self) {
        self.primary = Screen::new(self.cols, self.rows);
        self.alternate = None;
        self.use_alternate = false;
        self.history.clear();
        self.style = Style::default();
        self.saved_style = Style::default();
        self.cursor_visible = true;
        self.cursor_shape = CursorShape::Block;
        self.cursor_blinking = true;
        self.app_cursor_keys = false;
        self.origin_mode = false;
        self.auto_wrap = true;
        self.mouse_tracking = MouseTracking::Disabled;
        self.mouse_sgr = false;
        self.bracketed_paste = false;
        self.view_offset = 0;
        self.title = config::APP_NAME.to_owned();
        self.responses.clear();
        self.response_bytes = 0;
        self.clipboard_requests.clear();
    }

    pub fn dispatch_csi_with_subparams(
        &mut self,
        params: &[Option<u16>],
        colon_params: &[Option<Vec<Option<u16>>>],
        intermediates: &[u8],
        private_prefix: Option<u8>,
        action: u8,
    ) {
        let value = |index: usize, default: u16| -> u16 {
            params.get(index).and_then(|v| *v).filter(|v| *v != 0).unwrap_or(default)
        };
        let count = value(0, 1) as usize;
        let private = private_prefix == Some(b'?');

        match action {
            b'A' => self.move_cursor_relative(-(count as isize), 0),
            b'B' | b'e' => self.move_cursor_relative(count as isize, 0),
            b'C' | b'a' => self.move_cursor_relative(0, count as isize),
            b'D' => self.move_cursor_relative(0, -(count as isize)),
            b'E' => {
                self.move_cursor_relative(count as isize, 0);
                self.carriage_return();
            }
            b'F' => {
                self.move_cursor_relative(-(count as isize), 0);
                self.carriage_return();
            }
            b'G' | b'`' => {
                let row = self.cursor().1;
                self.move_cursor(row, value(0, 1).saturating_sub(1) as usize);
            }
            b'd' => {
                let col = self.cursor().0;
                self.position_cursor(value(0, 1).saturating_sub(1) as usize, col);
            }
            b'H' | b'f' => self.position_cursor(
                value(0, 1).saturating_sub(1) as usize,
                value(1, 1).saturating_sub(1) as usize,
            ),
            b'Z' => {
                let repetitions = count.min(self.cols);
                for _ in 0..repetitions { self.back_tab(); }
            },
            b'J' => self.erase_display(params.first().and_then(|v| *v).unwrap_or(0)),
            b'K' => self.erase_line(params.first().and_then(|v| *v).unwrap_or(0)),
            b'm' => self.sgr_with_subparams(params, colon_params),
            b'r' => {
                let top = value(0, 1).saturating_sub(1) as usize;
                let bottom = value(1, self.rows as u16).saturating_sub(1) as usize;
                self.set_scroll_region(top, bottom);
            }
            b's' => self.save_cursor(),
            b'u' => self.restore_cursor(),
            b'@' => self.insert_chars(count),
            b'P' => self.delete_chars(count),
            b'X' => self.erase_chars(count),
            b'L' => self.insert_lines(count),
            b'M' => self.delete_lines(count),
            b'S' => {
                let (top, bottom) = { let s = self.screen(); (s.scroll_top, s.scroll_bottom) };
                self.scroll_up(top, bottom, count);
            }
            b'T' => {
                let (top, bottom) = { let s = self.screen(); (s.scroll_top, s.scroll_bottom) };
                self.scroll_down(top, bottom, count);
            }
            b'h' | b'l' => {
                let enabled = action == b'h';
                for mode in params.iter().filter_map(|v| *v) {
                    self.set_mode(private, mode, enabled);
                }
            }
            b'n' => match params.first().and_then(|v| *v).unwrap_or(0) {
                5 => self.push_response(b"\x1b[0n"),
                6 => {
                    let (col, row) = self.cursor();
                    let report_row = if self.origin_mode {
                        row.saturating_sub(self.screen().scroll_top) + 1
                    } else {
                        row + 1
                    };
                    let reply = if private {
                        format!("\x1b[?{};{}R", report_row, col + 1)
                    } else {
                        format!("\x1b[{};{}R", report_row, col + 1)
                    };
                    self.push_response(reply.as_bytes());
                }
                _ => {}
            },
            b'c' => {
                if private_prefix == Some(b'>') { self.push_response(b"\x1b[>0;1;0c"); }
                else { self.push_response(b"\x1b[?62;4c"); }
            }
            b'g' => self.clear_tab_stops(params.first().and_then(|v| *v).unwrap_or(0)),
            b'p' if intermediates == &b"!"[..] => self.reset(),
            b'q' if private_prefix.is_none() && intermediates == &b" "[..] => self.set_cursor_style(value(0, 0)),
            _ => {}
        }
    }

    fn sgr_with_subparams(
        &mut self,
        params: &[Option<u16>],
        colon_params: &[Option<Vec<Option<u16>>>],
    ) {
        if params.is_empty() {
            self.style = Style::default();
            return;
        }
        let mut i = 0;
        while i < params.len() {
            let n = params[i].unwrap_or(0);
            if let Some(parts) = colon_params
                .get(i)
                .and_then(Option::as_ref)
                .filter(|parts| parts.len() > 1)
            {
                match n {
                    4 => {
                        self.style.underline = match parts.get(1).and_then(|v| *v).unwrap_or(0) {
                            1 => UnderlineStyle::Single,
                            2 => UnderlineStyle::Double,
                            3 => UnderlineStyle::Curly,
                            4 => UnderlineStyle::Dotted,
                            5 => UnderlineStyle::Dashed,
                            _ => UnderlineStyle::None,
                        };
                    }
                    38 | 48 | 58 => {
                        if let Some(color) = parse_colon_color(parts) {
                            self.set_sgr_color(n, color);
                        }
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            match n {
                0 => self.style = Style::default(),
                1 => self.style.bold = true,
                2 => self.style.faint = true,
                3 => self.style.italic = true,
                4 => self.style.underline = UnderlineStyle::Single,
                5 | 6 => self.style.blink = true,
                7 => self.style.reverse = true,
                8 => self.style.invisible = true,
                9 => self.style.strike = true,
                21 => self.style.underline = UnderlineStyle::Double,
                22 => { self.style.bold = false; self.style.faint = false; }
                23 => self.style.italic = false,
                24 => self.style.underline = UnderlineStyle::None,
                25 => self.style.blink = false,
                27 => self.style.reverse = false,
                28 => self.style.invisible = false,
                29 => self.style.strike = false,
                53 => self.style.overline = true,
                55 => self.style.overline = false,
                59 => self.style.underline_color = None,
                30..=37 => self.style.fg = Color::Indexed((n - 30) as u8),
                39 => self.style.fg = Color::DefaultFg,
                40..=47 => self.style.bg = Color::Indexed((n - 40) as u8),
                49 => self.style.bg = Color::DefaultBg,
                90..=97 => self.style.fg = Color::Indexed((n - 90 + 8) as u8),
                100..=107 => self.style.bg = Color::Indexed((n - 100 + 8) as u8),
                38 | 48 | 58 => {
                    if let Some(mode) = params.get(i + 1).and_then(|v| *v) {
                        let color = match mode {
                            5 => params.get(i + 2).and_then(|v| *v)
                                .map(|v| Color::Indexed(v.min(255) as u8)),
                            2 => {
                                let r = params.get(i + 2).and_then(|v| *v);
                                let g = params.get(i + 3).and_then(|v| *v);
                                let b = params.get(i + 4).and_then(|v| *v);
                                match (r, g, b) {
                                    (Some(r), Some(g), Some(b)) => Some(Color::Rgb(Rgb::new(
                                        r.min(255) as u8,
                                        g.min(255) as u8,
                                        b.min(255) as u8,
                                    ))),
                                    _ => None,
                                }
                            }
                            _ => None,
                        };
                        if let Some(color) = color {
                            self.set_sgr_color(n, color);
                        }
                        i += if mode == 5 { 2 } else if mode == 2 { 4 } else { 1 };
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    fn set_sgr_color(&mut self, code: u16, color: Color) {
        match code {
            38 => self.style.fg = color,
            48 => self.style.bg = color,
            58 => self.style.underline_color = Some(color),
            _ => {}
        }
    }

    pub fn resolve_color(color: Color) -> Rgb {
        match color {
            Color::DefaultFg => Rgb::new(config::FOREGROUND.0, config::FOREGROUND.1, config::FOREGROUND.2),
            Color::DefaultBg => Rgb::new(config::BACKGROUND.0, config::BACKGROUND.1, config::BACKGROUND.2),
            Color::Rgb(rgb) => rgb,
            Color::Indexed(index) => indexed_color(index),
        }
    }
}

/// Parses ISO colon-form extended colors.
fn parse_colon_color(parts: &[Option<u16>]) -> Option<Color> {
    match parts.get(1).and_then(|value| *value)? {
        5 if parts.len() == 3 => parts.get(2).and_then(|value| *value)
            .map(|index| Color::Indexed(index.min(255) as u8)),
        2 => {
            let rgb_start = match parts.len() {
                5 => 2,
                6 if matches!(parts.get(2).copied(), Some(None) | Some(Some(0))) => 3,
                _ => return None,
            };
            let (r, g, b) = (
                parts.get(rgb_start).and_then(|value| *value)?,
                parts.get(rgb_start + 1).and_then(|value| *value)?,
                parts.get(rgb_start + 2).and_then(|value| *value)?,
            );
            Some(Color::Rgb(Rgb::new(
                r.min(255) as u8,
                g.min(255) as u8,
                b.min(255) as u8,
            )))
        }
        _ => None,
    }
}

/// Style used for cells created by erase/delete/insert/scroll operations.
/// Like xterm and st, only the background colour is inherited (BCE); text
/// attributes such as underline, strike, overline, reverse, blink and
/// invisible must never leak onto blank cells, otherwise erased text leaves
/// stray lines or solid blocks behind.
fn erase_style(current: Style) -> Style {
    Style { bg: current.bg, ..Style::default() }
}

/// Clears both halves of a wide-character pair that overlaps `col`.
/// This local operation keeps the hot character-write path O(1).
fn clear_wide_pair_at(line: &mut [Cell], col: usize, blank: Cell) {
    if col >= line.len() {
        return;
    }
    if line[col].wide_dummy {
        let has_lead = col > 0
            && !line[col - 1].wide_dummy
            && line[col - 1].display_width() > 1;
        line[col] = blank;
        if has_lead {
            line[col - 1] = blank;
        }
    } else if line[col].display_width() > 1 {
        line[col] = blank;
        if col + 1 < line.len() && line[col + 1].wide_dummy {
            line[col + 1] = blank;
        }
    }
}

/// Repairs split wide-character pairs after bulk edits, erases, or resizes.
/// A wide lead cell and its dummy continuation must always remain adjacent.
fn normalize_wide_cells(line: &mut [Cell], blank: Cell) {
    let mut col = 0;
    while col < line.len() {
        if line[col].wide_dummy {
            let has_lead = col > 0
                && !line[col - 1].wide_dummy
                && line[col - 1].display_width() > 1;
            if !has_lead {
                line[col] = blank;
            }
            col += 1;
            continue;
        }

        let is_wide = line[col].display_width() > 1;
        if is_wide {
            if col + 1 < line.len() && line[col + 1].wide_dummy {
                col += 2;
            } else {
                line[col] = blank;
                col += 1;
            }
        } else {
            col += 1;
        }
    }
}

/// Repairs wide pairs split by blanking `start..end`. Only the two boundaries
/// can be affected, so this is O(1) instead of a whole-line rescan.
fn repair_wide_edges(line: &mut [Cell], start: usize, end: usize, blank: Cell) {
    // Left edge: a lead cell just before `start` lost its dummy.
    if start > 0 && start < line.len() {
        let prev = &line[start - 1];
        if !prev.wide_dummy && prev.display_width() > 1 && !line[start].wide_dummy {
            line[start - 1] = blank;
        }
    }
    // Right edge: a dummy at `end` lost its lead.
    if end < line.len() && line[end].wide_dummy {
        let has_lead = end > 0
            && !line[end - 1].wide_dummy
            && line[end - 1].display_width() > 1;
        if !has_lead {
            line[end] = blank;
        }
    }
}

fn word_class(ch: char) -> u8 {
    if ch.is_alphanumeric() || ch == '_' { 1 }
    else if ch.is_whitespace() { 0 }
    else { 2 }
}

fn word_class_at(line: &[Cell], col: usize) -> u8 {
    let Some(cell) = line.get(col) else { return 0; };
    if cell.wide_dummy {
        line.get(col.saturating_sub(1)).map(|previous| word_class(previous.ch)).unwrap_or(0)
    } else {
        word_class(cell.ch)
    }
}

pub fn indexed_color(index: u8) -> Rgb {
    if index < 16 {
        let (r, g, b) = config::ANSI_PALETTE[index as usize];
        return Rgb::new(r, g, b);
    }
    if index < 232 {
        let n = index - 16;
        let levels = [0, 95, 135, 175, 215, 255];
        let r = levels[(n / 36) as usize];
        let g = levels[((n % 36) / 6) as usize];
        let b = levels[(n % 6) as usize];
        return Rgb::new(r, g, b);
    }
    let gray = 8 + (index - 232) * 10;
    Rgb::new(gray, gray, gray)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sgr_supports_double_underline_overline_and_underline_color() {
        let mut term = Terminal::new(8, 2);
        let mut parser = crate::parser::VtParser::new();
        parser.advance(&mut term, b"\x1b[1;21;53;58;5;196mX");
        let styled = term.line(0).unwrap()[0].style;
        assert!(styled.bold);
        assert_eq!(styled.underline, UnderlineStyle::Double);
        assert!(styled.overline);
        assert_eq!(styled.underline_color, Some(Color::Indexed(196)));
        parser.advance(&mut term, b"\x1b[3;58;2;10;20;30mZ");
        let truecolor = term.line(0).unwrap()[1].style;
        assert!(truecolor.italic);
        assert_eq!(truecolor.underline_color, Some(Color::Rgb(Rgb::new(10, 20, 30))));
        parser.advance(&mut term, b"\x1b[4mW");
        assert_eq!(term.line(0).unwrap()[2].style.underline, UnderlineStyle::Single);
        parser.advance(&mut term, b"\x1b[22;24;55;59mY");
        let reset = term.line(0).unwrap()[3].style;
        assert!(!reset.bold);
        assert_eq!(reset.underline, UnderlineStyle::None);
        assert!(!reset.overline);
        assert_eq!(reset.underline_color, None);
    }

    #[test]
    fn sgr_21_sets_double_underline_without_clearing_bold_or_faint() {
        let mut term = Terminal::new(8, 2);
        let mut parser = crate::parser::VtParser::new();
        parser.advance(&mut term, b"\x1b[1;2;21mX");
        let style = term.line(0).unwrap()[0].style;
        assert!(style.bold);
        assert!(style.faint);
        assert_eq!(style.underline, UnderlineStyle::Double);
        parser.advance(&mut term, b"\x1b[22mY");
        let style = term.line(0).unwrap()[1].style;
        assert!(!style.bold);
        assert!(!style.faint);
        assert_eq!(style.underline, UnderlineStyle::Double);
    }

    #[test]
    fn visible_blinking_text_is_detected_for_event_driven_redraw() {
        let mut term = Terminal::new(8, 2);
        let mut parser = crate::parser::VtParser::new();
        assert!(!term.has_visible_blinking_text());
        parser.advance(&mut term, b"\x1b[5mX");
        assert!(term.has_visible_blinking_text());
        term.reset();
        assert!(!term.has_visible_blinking_text());
        parser.advance(&mut term, b"\x1b[5;8mY");
        assert!(!term.has_visible_blinking_text());
    }

    #[test]
    fn combining_marks_attach_to_previous_cell_and_survive_selection() {
        let mut term = Terminal::new(8, 2);
        term.put_char('e');
        term.put_char('\u{301}');
        let cell = term.line(0).unwrap()[0];
        assert_eq!(cell.ch, 'e');
        assert_eq!(cell.combining_marks(), &['\u{301}']);
        assert_eq!(term.selection_text(Selection::new((0, 0), (0, 0))), "e\u{301}");
        assert_eq!(term.cursor(), (1, 0));
    }

    #[test]
    fn combining_mark_at_right_margin_without_autowrap_stays_with_last_cell() {
        let mut term = Terminal::new(4, 2);
        term.set_mode(true, 7, false);
        term.move_cursor(0, 3);
        term.put_char('x');
        term.put_char('\u{301}');
        let cell = term.line(0).unwrap()[3];
        assert_eq!(cell.ch, 'x');
        assert_eq!(cell.combining_marks(), &['\u{301}']);
    }

    #[test]
    fn combining_mark_attaches_to_wide_glyph_base_not_dummy_cell() {
        let mut term = Terminal::new(8, 2);
        term.put_char('界');
        term.put_char('\u{301}');
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, '界');
        assert_eq!(line[0].combining_marks(), &['\u{301}']);
        assert!(line[1].wide_dummy);
        assert_eq!(term.selection_text(Selection::new((0, 0), (1, 0))), "界\u{301}");
    }

    #[test]
    fn leading_combining_mark_uses_dotted_circle_base() {
        let mut term = Terminal::new(8, 2);
        term.put_char('\u{301}');
        let cell = term.line(0).unwrap()[0];
        assert_eq!(cell.ch, '\u{25cc}');
        assert_eq!(cell.combining_marks(), &['\u{301}']);
    }

    #[test]
    fn grapheme_extension_count_is_bounded_and_reset_on_overwrite() {
        let mut term = Terminal::new(8, 2);
        term.put_char('a');
        for mark in ['\u{300}', '\u{301}', '\u{302}', '\u{303}', '\u{304}', '\u{305}', '\u{306}', '\u{307}', '\u{308}', '\u{309}'] {
            term.put_char(mark);
        }
        assert_eq!(term.line(0).unwrap()[0].combining_marks().len(), MAX_COMBINING_MARKS_PER_CELL);
        term.move_cursor(0, 0);
        term.put_char('b');
        assert!(term.line(0).unwrap()[0].combining_marks().is_empty());
    }

    #[test]
    fn zwj_family_emoji_is_kept_in_one_wide_cell_and_selection_preserves_sequence() {
        let mut term = Terminal::new(8, 2);
        let family = "👨‍👩‍👧‍👦";
        for scalar in family.chars().chain(std::iter::once('X')) {
            term.put_char(scalar);
        }
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, '👨');
        assert_eq!(line[0].display_width(), 2);
        assert!(line[1].wide_dummy);
        assert_eq!(line[2].ch, 'X');
        assert_eq!(term.selection_text(Selection::new((0, 0), (2, 0))), format!("{family}X"));
        assert_eq!(term.cursor(), (3, 0));
    }

    #[test]
    fn regional_indicator_pair_is_one_flag_grapheme() {
        let mut term = Terminal::new(8, 2);
        let flag = "🇮🇩";
        for scalar in flag.chars().chain(std::iter::once('A')) {
            term.put_char(scalar);
        }
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, '🇮');
        assert_eq!(line[0].grapheme_tail(), &['🇩']);
        assert!(line[1].wide_dummy);
        assert_eq!(line[2].ch, 'A');
        assert_eq!(term.selection_text(Selection::new((0, 0), (2, 0))), "🇮🇩A");
    }

    #[test]
    fn emoji_variation_selector_expands_single_cell_to_wide_grapheme() {
        let mut term = Terminal::new(8, 2);
        term.put_char('©');
        assert_eq!(term.line(0).unwrap()[0].display_width(), 1);
        term.put_char('\u{fe0f}');
        assert_eq!(term.line(0).unwrap()[0].display_width(), 2);
        assert!(term.line(0).unwrap()[1].wide_dummy);
        term.put_char('!');
        assert_eq!(term.line(0).unwrap()[2].ch, '!');
        assert_eq!(term.selection_text(Selection::new((0, 0), (2, 0))), "©\u{fe0f}!");
    }

    #[test]
    fn emoji_variation_selector_at_right_margin_does_not_create_orphan_wide_cell() {
        let mut term = Terminal::new(4, 2);
        term.set_mode(true, 7, false);
        term.move_cursor(0, 3);
        term.put_char('©');
        term.put_char('\u{fe0f}');
        let line = term.line(0).unwrap();
        assert_eq!(line[3].ch, '©');
        assert_eq!(line[3].display_width(), 1);
        assert!(!line[3].wide_dummy);
        assert_eq!(term.selection_text(Selection::new((3, 0), (3, 0))), "©\u{fe0f}");
    }

    #[test]
    fn hangul_jamo_sequence_is_one_grapheme_cluster() {
        // Escapes are mandatory: paste can NFC-normalize L+V+T into 한.
        let jamo = "\u{1112}\u{1161}\u{11ab}";
        assert_eq!(jamo.chars().count(), 3, "test input must stay decomposed");
        let mut term = Terminal::new(8, 2);
        for scalar in jamo.chars().chain(std::iter::once('!')) {
            term.put_char(scalar);
        }
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, '\u{1112}');
        assert_eq!(line[0].grapheme_tail(), &['\u{1161}', '\u{11ab}']);
        assert_eq!(line[0].display_width(), 2);
        assert!(line[1].wide_dummy);
        assert_eq!(line[2].ch, '!');
        assert_eq!(
            term.selection_text(Selection::new((0, 0), (2, 0))),
            format!("{jamo}!")
        );
    }

    #[test]
    fn non_extending_scalar_starts_a_new_grapheme_cell() {
        let mut term = Terminal::new(8, 2);
        term.put_char('A');
        term.put_char('B');
        assert_eq!(term.line(0).unwrap()[0].grapheme_tail(), &[]);
        assert_eq!(term.line(0).unwrap()[1].ch, 'B');
        assert_eq!(term.cursor(), (2, 0));
    }

    #[test]
    fn decscusr_selects_cursor_shape_and_blink_policy() {
        let mut term = Terminal::new(8, 2);
        let mut parser = crate::parser::VtParser::new();
        parser.advance(&mut term, b"\x1b[2 q");
        assert_eq!(term.cursor_shape(), CursorShape::Block);
        assert!(!term.cursor_blinking());
        parser.advance(&mut term, b"\x1b[3 q");
        assert_eq!(term.cursor_shape(), CursorShape::Underline);
        assert!(term.cursor_blinking());
        parser.advance(&mut term, b"\x1b[6 q");
        assert_eq!(term.cursor_shape(), CursorShape::Bar);
        assert!(!term.cursor_blinking());
        parser.advance(&mut term, b"\x1b[9 q");
        assert_eq!(term.cursor_shape(), CursorShape::Bar);
        assert!(!term.cursor_blinking());
        term.reset();
        assert_eq!(term.cursor_shape(), CursorShape::Block);
        assert!(term.cursor_blinking());
    }

    #[test]
    fn scrollback_viewport_shows_history_and_returns_to_live_screen() {
        let mut term = Terminal::new(2, 2);
        for ch in ['A', 'B', 'C'] {
            term.put_char(ch);
            term.carriage_return();
            term.linefeed();
        }
        assert_eq!(term.history.len(), 2);
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'C');
        assert!(term.scroll_view(1));
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'B');
        assert!(term.scroll_view(1));
        assert_eq!(term.view_offset(), 2);
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'A');
        assert!(term.scroll_to_bottom());
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'C');
        assert!(!term.scroll_to_bottom());
    }

    #[test]
    fn scrollback_viewport_stays_anchored_when_new_output_arrives() {
        let mut term = Terminal::new(2, 2);
        for ch in ['A', 'B', 'C'] {
            term.put_char(ch);
            term.carriage_return();
            term.linefeed();
        }
        term.scroll_view(2);
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'A');
        term.put_char('D');
        term.carriage_return();
        term.linefeed();
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'A');
    }

    #[test]
    fn bracketed_paste_mode_tracks_dec_private_mode_2004() {
        let mut term = Terminal::new(80, 24);
        let mut parser = crate::parser::VtParser::new();
        parser.advance(&mut term, b"\x1b[?2004h");
        assert!(term.bracketed_paste());
        parser.advance(&mut term, b"\x1b[?2004l");
        assert!(!term.bracketed_paste());
        parser.advance(&mut term, b"\x1b[?2004h\x1bc");
        assert!(!term.bracketed_paste());
    }

    #[test]
    fn selection_text_extracts_viewport_text_and_omits_wide_dummy_cells() {
        let mut term = Terminal::new(8, 2);
        for ch in "hello".chars() { term.put_char(ch); }
        term.carriage_return();
        term.linefeed();
        for ch in "界!".chars() { term.put_char(ch); }
        let selection = Selection::new((1, 0), (2, 1));
        assert_eq!(term.selection_text(selection), "ello\n界!");
    }

    #[test]
    fn full_line_selection_trims_trailing_cell_padding() {
        let mut term = Terminal::new(8, 2);
        for ch in "abc".chars() { term.put_char(ch); }
        let selection = Selection::new((0, 0), (7, 0));
        assert_eq!(term.selection_text(selection), "abc");
    }

    #[test]
    fn selection_bounds_are_direction_independent() {
        let forward = Selection::new((1, 0), (4, 2));
        let reverse = Selection::new((4, 2), (1, 0));
        assert_eq!(forward.bounds(), reverse.bounds());
        assert!(forward.contains(1, 0));
        assert!(forward.contains(2, 3));
        assert!(!forward.contains(2, 5));
    }

    #[test]
    fn word_bounds_snap_to_unicode_words_and_punctuation_runs() {
        let mut term = Terminal::new(16, 2);
        for ch in "hello, 世界!".chars() { term.put_char(ch); }
        assert_eq!(term.word_bounds((2, 0)), ((0, 0), (4, 0)));
        assert_eq!(term.word_bounds((5, 0)), ((5, 0), (5, 0)));
        assert_eq!(term.word_bounds((8, 0)), ((7, 0), (10, 0)));
    }

    #[test]
    fn clipboard_requests_are_bounded_and_drained() {
        let mut term = Terminal::new(8, 2);
        for _ in 0..(config::MAX_CLIPBOARD_REQUESTS + 3) {
            term.request_clipboard_get(ClipboardSelection::Clipboard);
        }
        let requests = term.take_clipboard_requests();
        assert_eq!(requests.len(), config::MAX_CLIPBOARD_REQUESTS);
        assert!(term.take_clipboard_requests().is_empty());
    }

    #[test]
    fn mouse_modes_can_be_enabled_and_disabled_without_affecting_other_modes() {
        let mut term = Terminal::new(80, 24);
        term.set_mode(true, 1006, true);
        term.set_mode(true, 1002, true);
        assert_eq!(term.mouse_tracking(), MouseTracking::ButtonEvent);
        assert_eq!(term.report_mouse(0, 0, 0, false, false).unwrap(), b"\x1b[<0;1;1M".to_vec());
        term.set_mode(true, 1006, false);
        assert_eq!(term.report_mouse(0, 0, 0, false, false).unwrap(), vec![0x1b, b'[', b'M', 32, 33, 33]);
        term.set_mode(true, 1003, true);
        term.set_mode(true, 1002, false);
        assert_eq!(term.mouse_tracking(), MouseTracking::AnyEvent);
        term.set_mode(true, 1003, false);
        assert_eq!(term.mouse_tracking(), MouseTracking::Disabled);
    }

    #[test]
    fn mouse_tracking_modes_are_mutually_exclusive_and_report_x10() {
        let mut term = Terminal::new(80, 24);
        term.set_mode(true, 9, true);
        assert_eq!(term.mouse_tracking(), MouseTracking::X10);
        term.set_mode(true, 1000, true);
        assert_eq!(term.mouse_tracking(), MouseTracking::Normal);
        term.set_mode(true, 1000, false);
        assert_eq!(term.mouse_tracking(), MouseTracking::Disabled);
        assert_eq!(term.report_mouse(0, 4, 2, false, false), None);
    }

    #[test]
    fn mouse_reporting_supports_legacy_and_sgr_encodings() {
        let mut term = Terminal::new(80, 24);
        term.set_mode(true, 1000, true);
        assert_eq!(term.report_mouse(0, 4, 2, false, false).unwrap(), vec![0x1b, b'[', b'M', 32, 37, 35]);
        assert_eq!(term.report_mouse(0, 4, 2, true, false).unwrap(), vec![0x1b, b'[', b'M', 35, 37, 35]);
        term.set_mode(true, 1006, true);
        assert_eq!(term.report_mouse(4, 4, 2, false, true).unwrap(), b"\x1b[<36;5;3M".to_vec());
        assert_eq!(term.report_mouse(4, 4, 2, true, false).unwrap(), b"\x1b[<4;5;3m".to_vec());
    }

    #[test]
    fn mouse_coordinates_are_bounded_in_legacy_encoding() {
        let mut term = Terminal::new(512, 256);
        term.set_mode(true, 1000, true);
        let report = term.report_mouse(2, usize::MAX, usize::MAX, false, false).unwrap();
        assert_eq!(report, vec![0x1b, b'[', b'M', 34, 255, 255]);
    }

    #[test]
    fn alternate_screen_hides_primary_scrollback_viewport() {
        let mut term = Terminal::new(2, 2);
        for ch in ['A', 'B', 'C'] {
            term.put_char(ch);
            term.carriage_return();
            term.linefeed();
        }
        term.scroll_view(2);
        term.set_alternate_screen(true);
        assert_eq!(term.view_offset(), 0);
        assert_eq!(term.display_line(0).unwrap()[0].ch, ' ');
        assert!(!term.scroll_view(1));
        term.set_alternate_screen(false);
        assert_eq!(term.display_line(0).unwrap()[0].ch, 'C');
    }

    #[test]
    fn dimensions_are_bounded() {
        let term = Terminal::new(usize::MAX, usize::MAX);
        assert_eq!(term.cols(), config::MAX_COLS);
        assert_eq!(term.rows(), config::MAX_ROWS);
    }

    #[test]
    fn wide_glyph_occupies_two_cells() {
        let mut term = Terminal::new(4, 2);
        term.put_char('界');
        let line = term.line(0).expect("line exists");
        assert_eq!(line[0].ch, '界');
        assert!(line[1].wide_dummy);
        assert_eq!(term.cursor(), (2, 0));
    }

    #[test]
    fn full_screen_scroll_keeps_bounded_history() {
        let mut term = Terminal::new(2, 2);
        term.put_char('A');
        term.carriage_return();
        term.linefeed();
        term.put_char('B');
        term.carriage_return();
        term.linefeed();
        term.put_char('C');
        assert_eq!(term.line(0).unwrap()[0].ch, 'B');
        assert_eq!(term.line(1).unwrap()[0].ch, 'C');
        assert_eq!(term.history.front().unwrap()[0].ch, 'A');
    }

    #[test]
    fn linefeed_preserves_the_current_column() {
        let mut term = Terminal::new(4, 2);
        term.move_cursor(0, 2);
        term.linefeed();
        assert_eq!(term.cursor(), (2, 1));
    }

    #[test]
    fn scrollback_cell_budget_is_enforced_for_wide_grids() {
        let mut term = Terminal::new(config::MAX_COLS, 2);
        for _ in 0..(config::MAX_SCROLLBACK_CELLS / config::MAX_COLS + 100) {
            term.linefeed();
        }
        assert!(term.history.len() * term.cols() <= config::MAX_SCROLLBACK_CELLS);
    }

    #[test]
    fn private_alternate_screen_does_not_destroy_primary() {
        let mut term = Terminal::new(4, 2);
        term.put_char('P');
        term.set_alternate_screen(true);
        term.put_char('A');
        term.set_alternate_screen(false);
        assert_eq!(term.line(0).unwrap()[0].ch, 'P');
    }

    #[test]
    fn alternate_screen_1049_restores_primary_cursor() {
        let mut term = Terminal::new(8, 3);
        term.move_cursor(2, 5);
        term.set_mode(true, 1049, true);
        term.move_cursor(0, 0);
        term.set_mode(true, 1049, false);
        assert_eq!(term.cursor(), (5, 2));
    }

    #[test]
    fn alternate_screen_47_preserves_its_contents() {
        let mut term = Terminal::new(8, 3);
        term.set_mode(true, 47, true);
        term.put_char('A');
        term.set_mode(true, 47, false);
        term.set_mode(true, 47, true);
        assert_eq!(term.line(0).unwrap()[0].ch, 'A');
    }

    #[test]
    fn alternate_screen_1047_clears_when_reentered() {
        let mut term = Terminal::new(8, 3);
        term.set_mode(true, 1047, true);
        term.put_char('A');
        term.set_mode(true, 1047, false);
        term.set_mode(true, 1047, true);
        assert_eq!(term.line(0).unwrap()[0].ch, ' ');
    }

    #[test]
    fn private_mode_1048_saves_and_restores_the_cursor() {
        let mut term = Terminal::new(8, 3);
        term.move_cursor(2, 5);
        term.set_mode(true, 1048, true);
        term.move_cursor(0, 0);
        term.set_mode(true, 1048, false);
        assert_eq!(term.cursor(), (5, 2));
    }

    #[test]
    fn device_responses_have_a_hard_byte_limit() {
        let mut term = Terminal::new(8, 2);
        for _ in 0..(config::MAX_RESPONSE_BYTES / 4 + 100) {
            term.push_response(b"\x1b[0n");
        }
        let responses = term.take_responses();
        let response_bytes: usize = responses.iter().map(Vec::len).sum();
        assert!(response_bytes <= config::MAX_RESPONSE_BYTES);
    }

    #[test]
    fn truecolor_sgr_is_clamped() {
        let mut term = Terminal::new(4, 2);
        let mut parser = crate::parser::VtParser::new();
        parser.advance(&mut term, b"\x1b[38;2;999;1;2mX");
        assert_eq!(
            term.line(0).unwrap()[0].style.fg,
            Color::Rgb(Rgb::new(255, 1, 2))
        );
    }

    #[test]
    fn default_and_custom_tab_stops_are_honored() {
        let mut term = Terminal::new(20, 2);
        term.tab();
        assert_eq!(term.cursor(), (8, 0));
        term.move_cursor(0, 3);
        term.set_tab_stop();
        term.move_cursor(0, 0);
        term.tab();
        assert_eq!(term.cursor(), (3, 0));
        term.clear_tab_stops(3);
        term.move_cursor(0, 0);
        term.tab();
        assert_eq!(term.cursor(), (19, 0));
    }

    #[test]
    fn back_tab_moves_to_previous_tab_stop() {
        let mut term = Terminal::new(24, 2);
        term.move_cursor(0, 18);
        term.dispatch_csi_with_subparams(&[Some(2)], &[], &[], None, b'Z');
        assert_eq!(term.cursor(), (8, 0));
    }

    #[test]
    fn origin_mode_applies_scroll_region_to_cursor_addressing() {
        let mut term = Terminal::new(10, 5);
        term.set_scroll_region(1, 3);
        term.set_mode(true, 6, true);
        assert_eq!(term.cursor(), (0, 1));
        term.dispatch_csi_with_subparams(&[Some(2), Some(4)], &[], &[], None, b'H');
        assert_eq!(term.cursor(), (3, 2));
        term.dispatch_csi_with_subparams(&[Some(99), Some(1)], &[], &[], None, b'H');
        assert_eq!(term.cursor(), (0, 3));
        term.move_cursor_relative(10, 0);
        assert_eq!(term.cursor(), (0, 3));
        term.set_mode(true, 6, false);
        assert_eq!(term.cursor(), (0, 0));
    }

    #[test]
    fn autowrap_mode_can_be_disabled() {
        let mut term = Terminal::new(3, 2);
        term.set_mode(true, 7, false);
        for ch in ['a', 'b', 'c', 'd'] { term.put_char(ch); }
        assert_eq!(term.line(0).unwrap()[2].ch, 'd');
        assert_eq!(term.line(1).unwrap()[0].ch, ' ');
        assert_eq!(term.cursor(), (2, 0));
    }

    #[test]
    fn overwriting_half_of_wide_glyph_repairs_the_pair() {
        let mut term = Terminal::new(6, 2);
        term.put_char('界');
        term.carriage_return();
        term.put_char('x');
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, 'x');
        assert_eq!(line[1].ch, ' ');
        assert!(!line[1].wide_dummy);
        term.move_cursor(0, 2);
        term.put_char('界');
        term.move_cursor(0, 3);
        term.put_char('y');
        let line = term.line(0).unwrap();
        assert_eq!(line[2].ch, ' ');
        assert_eq!(line[3].ch, 'y');
        assert!(!line[2].wide_dummy);
    }

    #[test]
    fn resize_does_not_leave_half_of_a_wide_glyph() {
        let mut term = Terminal::new(4, 2);
        term.move_cursor(0, 2);
        term.put_char('界');
        term.resize(3, 2);
        let line = term.line(0).unwrap();
        assert!(!line[2].wide_dummy);
        assert_eq!(line[2].ch, ' ');
    }

    // NEW TEST: backspace with safe indexing does not panic
    #[test]
    fn backspace_at_column_zero_does_not_panic() {
        let mut term = Terminal::new(4, 2);
        term.move_cursor(0, 0);
        term.backspace();
        assert_eq!(term.cursor(), (0, 0));
    }

    // NEW TEST: backspace over wide dummy steps back to lead cell
    #[test]
    fn backspace_over_wide_dummy_steps_to_lead_cell() {
        let mut term = Terminal::new(8, 2);
        term.put_char('界');
        term.put_char('X');
        assert_eq!(term.cursor(), (3, 0));
        term.backspace(); // over 'X'
        assert_eq!(term.cursor(), (2, 0));
        term.backspace(); // over wide dummy -> lead
        assert_eq!(term.cursor(), (0, 0));
    }

    // NEW TEST: wide char at last column with autowrap does not create orphan
    #[test]
    fn wide_char_at_last_column_with_autowrap_wraps_to_next_row() {
        let mut term = Terminal::new(4, 2);
        term.move_cursor(0, 3);
        term.put_char('界');
        let first = term.line(0).unwrap();
        assert_eq!(first[3].ch, ' ');
        assert!(!first[3].wide_dummy);
        let second = term.line(1).unwrap();
        assert_eq!(second[0].ch, '界');
        assert!(second[1].wide_dummy);
        assert_eq!(term.cursor(), (2, 1));
    }

    #[test]
    fn wide_char_at_last_column_without_autowrap_writes_replacement() {
        let mut term = Terminal::new(4, 2);
        term.set_mode(true, 7, false);
        term.move_cursor(0, 3);
        term.put_char('界');
        let line = term.line(0).unwrap();
        assert_eq!(line[3].ch, '\u{fffd}');
        assert_eq!(line[3].display_width(), 1);
        assert!(!line[3].wide_dummy);
        assert_eq!(term.line(1).unwrap()[0].ch, ' ');
        assert_eq!(term.cursor(), (3, 0));
    }
    fn fill_row(term: &mut Terminal, text: &str) {
        term.move_cursor(0, 0);
        for ch in text.chars() { term.put_char(ch); }
    }

    #[test]
    fn erase_does_not_inherit_text_attributes_only_background() {
        let mut term = Terminal::new(8, 2);
        fill_row(&mut term, "abcdefgh");
        // underline + reverse + strike + red background
        term.dispatch_csi_with_subparams(&[Some(4), Some(7), Some(9), Some(41)], &[], &[], None, b'm');
        term.move_cursor(0, 2);
        term.erase_line(0);
        let cell = term.line(0).unwrap()[3];
        assert_eq!(cell.ch, ' ');
        assert_eq!(cell.style.underline, UnderlineStyle::None);
        assert!(!cell.style.reverse);
        assert!(!cell.style.strike);
        assert_eq!(cell.style.bg, Color::Indexed(1));
    }

    #[test]
    fn delete_chars_shifts_left_in_place_and_blanks_the_right_edge() {
        let mut term = Terminal::new(6, 1);
        fill_row(&mut term, "abcdef");
        term.move_cursor(0, 1);
        term.delete_chars(2);
        let text: String = term.line(0).unwrap().iter().map(|c| c.ch).collect();
        assert_eq!(text, "adef  ");
        assert_eq!(term.line(0).unwrap().len(), 6);
    }

    #[test]
    fn delete_and_insert_chars_clamp_huge_counts() {
        let mut term = Terminal::new(5, 1);
        fill_row(&mut term, "abcde");
        term.move_cursor(0, 2);
        term.delete_chars(usize::MAX / 2);
        let text: String = term.line(0).unwrap().iter().map(|c| c.ch).collect();
        assert_eq!(text, "ab   ");
        fill_row(&mut term, "abcde");
        term.move_cursor(0, 1);
        term.insert_chars(usize::MAX / 2);
        let text: String = term.line(0).unwrap().iter().map(|c| c.ch).collect();
        assert_eq!(text, "a    ");
    }

    #[test]
    fn insert_chars_shifts_right_and_drops_overflow() {
        let mut term = Terminal::new(6, 1);
        fill_row(&mut term, "abcdef");
        term.move_cursor(0, 1);
        term.insert_chars(2);
        let text: String = term.line(0).unwrap().iter().map(|c| c.ch).collect();
        assert_eq!(text, "a  bcd");
    }

    #[test]
    fn delete_chars_through_half_a_wide_glyph_leaves_no_orphans() {
        let mut term = Terminal::new(6, 1);
        fill_row(&mut term, "a界bc");
        // Delete the lead cell: the dummy must not survive on its own.
        term.move_cursor(0, 1);
        term.delete_chars(1);
        let line = term.line(0).unwrap();
        assert!(line.iter().all(|c| !c.wide_dummy));
        // Delete only the dummy half: the lead must not survive on its own.
        fill_row(&mut term, "a界bc");
        term.move_cursor(0, 2);
        term.delete_chars(1);
        let line = term.line(0).unwrap();
        assert!(line.iter().all(|c| !c.wide_dummy));
        assert!(line.iter().all(|c| c.display_width() == 1));
    }

    #[test]
    fn erase_chars_edges_repair_wide_pairs() {
        let mut term = Terminal::new(6, 1);
        fill_row(&mut term, "a界bc");
        term.move_cursor(0, 2); // starts on the dummy half
        term.erase_chars(1);
        let line = term.line(0).unwrap();
        assert!(line.iter().all(|c| !c.wide_dummy && c.display_width() == 1));
        fill_row(&mut term, "a界bc");
        term.move_cursor(0, 0);
        term.erase_chars(2); // ends between lead and dummy
        let line = term.line(0).unwrap();
        assert!(line.iter().all(|c| !c.wide_dummy && c.display_width() == 1));
    }

    #[test]
    fn scrolled_in_lines_use_background_only_erase_style() {
        let mut term = Terminal::new(4, 3);
        term.dispatch_csi_with_subparams(&[Some(4), Some(44)], &[], &[], None, b'm');
        term.linefeed();
        term.linefeed();
        term.linefeed();
        let cell = term.line(2).unwrap()[0];
        assert_eq!(cell.style.underline, UnderlineStyle::None);
        assert_eq!(cell.style.bg, Color::Indexed(4));
    }
}