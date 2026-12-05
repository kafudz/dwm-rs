use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arboard::{Clipboard, GetExtLinux, LinuxClipboardKind, SetExtLinux};
use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, OwnedDisplayHandle};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{Window, WindowId};

use crate::config;
use crate::parser::VtParser;
use crate::pty::{PtySession, UiEvent};
use crate::render::Renderer;
use crate::terminal::{ClipboardRequest, ClipboardSelection, MouseTracking, Selection, Terminal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectionMode {
    Character,
    Word,
    Line,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Osc52Policy {
    Disabled,
    Write,
    ReadWrite,
}

impl Osc52Policy {
    fn from_environment() -> Self {
        match std::env::var("ST_RUST_OSC52").ok().as_deref() {
            Some("write") => Self::Write,
            Some("read-write") => Self::ReadWrite,
            _ => Self::Disabled,
        }
    }
    fn allows_write(self) -> bool { matches!(self, Self::Write | Self::ReadWrite) }
    fn allows_read(self) -> bool { matches!(self, Self::ReadWrite) }
}

pub struct StRustApp {
    context: Context<OwnedDisplayHandle>,
    window: Option<Arc<Window>>,
    surface: Option<Surface<OwnedDisplayHandle, Arc<Window>>>,
    renderer: Renderer,
    terminal: Terminal,
    parser: VtParser,
    pty: PtySession,
    modifiers: ModifiersState,
    cursor_position: (f64, f64),
    pressed_mouse_buttons: [bool; 3],
    wheel_accumulator: f64,
    selection: Option<Selection>,
    selection_dragging: bool,
    selection_anchor: (usize, usize),
    selection_mode: SelectionMode,
    last_click: Option<(Instant, (usize, usize), u8)>,
    autoscroll_direction: Option<isize>,
    clipboard: Option<Clipboard>,
    osc52_policy: Osc52Policy,
    exit_message: Option<String>,
    focused: bool,
    cursor_blink_on: bool,
    next_cursor_blink: Instant,
    ime_preedit: Option<String>,
    // Frame pacing: coalesce PTY-driven redraws to ~60 Hz.
    last_frame: Instant,
    redraw_pending: bool,
    // Cached viewport blink scan; refreshed once per frame instead of on
    // every event-loop iteration.
    blink_text_present: bool,
}

impl StRustApp {
    pub fn new(
        context: Context<OwnedDisplayHandle>,
        renderer: Renderer,
        terminal: Terminal,
        pty: PtySession,
    ) -> Self {
        Self {
            context,
            window: None,
            surface: None,
            renderer,
            terminal,
            parser: VtParser::new(),
            pty,
            modifiers: ModifiersState::empty(),
            cursor_position: (0.0, 0.0),
            pressed_mouse_buttons: [false; 3],
            wheel_accumulator: 0.0,
            selection: None,
            selection_dragging: false,
            selection_anchor: (0, 0),
            selection_mode: SelectionMode::Character,
            last_click: None,
            autoscroll_direction: None,
            clipboard: Clipboard::new().ok(),
            osc52_policy: Osc52Policy::from_environment(),
            exit_message: None,
            focused: true,
            cursor_blink_on: true,
            next_cursor_blink: Instant::now()
                + Duration::from_millis(config::CURSOR_BLINK_INTERVAL_MS),
            ime_preedit: None,
            last_frame: Instant::now(),
            redraw_pending: false,
            blink_text_present: false,
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window { window.request_redraw(); }
    }

    /// FIX (CPU): coalesce output-driven redraws to the frame interval.
    /// Immediate user-driven redraws (mouse, resize, blink) still call
    /// `request_redraw` directly; `draw()` clears the pending flag.
    fn request_redraw_coalesced(&mut self) {
        self.redraw_pending = true;
        if self.last_frame.elapsed() >= Duration::from_millis(config::MIN_FRAME_INTERVAL_MS) {
            self.redraw_pending = false;
            self.request_redraw();
        }
    }

    fn change_font_size(&mut self, delta: Option<f32>) {
        let current_size = self.renderer.font_size();
        let requested = delta.map_or(config::FONT_SIZE, |amount| current_size + amount);
        match self.renderer.set_font_size(requested) {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => {
                eprintln!("st-rust: could not change font size: {error}");
                return;
            }
        }
        let (cell_width, cell_height) = self.renderer.cell_size();
        let width = self.terminal.cols()
            .saturating_mul(cell_width)
            .saturating_add(config::BORDER_PX.saturating_mul(2));
        let height = self.terminal.rows()
            .saturating_mul(cell_height)
            .saturating_add(config::BORDER_PX.saturating_mul(2));
        if let Some(window) = &self.window {
            let _ = window.request_inner_size(LogicalSize::new(width as f64, height as f64));
        }
        self.selection = None;
        self.selection_dragging = false;
        self.autoscroll_direction = None;
        self.request_redraw();
    }

    fn sync_size(&mut self, width: u32, height: u32) {
        let (cell_width, cell_height) = self.renderer.cell_size();
        let border = config::BORDER_PX.saturating_mul(2);
        let usable_width = (width as usize).saturating_sub(border);
        let usable_height = (height as usize).saturating_sub(border);
        let cols = (usable_width / cell_width.max(1)).clamp(2, config::MAX_COLS);
        let rows = (usable_height / cell_height.max(1)).clamp(2, config::MAX_ROWS);
        if cols != self.terminal.cols() || rows != self.terminal.rows() {
            self.selection = None;
            self.selection_dragging = false;
            self.autoscroll_direction = None;
        }
        self.terminal.resize(cols, rows);
        self.pty.resize(
            cols,
            rows,
            (cols.saturating_mul(cell_width)).min(u32::MAX as usize) as u32,
            (rows.saturating_mul(cell_height)).min(u32::MAX as usize) as u32,
        );
    }

    fn send_responses(&mut self) {
        for response in self.terminal.take_responses() { self.pty.write(response); }
    }

    fn draw(&mut self) {
        // Count the frame attempt even if the surface is unavailable so a
        // broken present path cannot spin the event loop.
        self.last_frame = Instant::now();
        self.redraw_pending = false;
        self.blink_text_present = self.terminal.has_visible_blinking_text();

        let Some(surface) = self.surface.as_mut() else { return; };
        let mut buffer = match surface.buffer_mut() {
            Ok(buffer) => buffer,
            Err(error) => {
                eprintln!("st-rust: could not acquire render buffer: {error}");
                return;
            }
        };
        let width = buffer.width().get() as usize;
        let height = buffer.height().get() as usize;
        self.renderer.render(
            &self.terminal,
            &mut buffer[..],
            width,
            height,
            self.selection,
            self.cursor_blink_on,
        );
        if let Some(preedit) = self.ime_preedit.as_deref() {
            self.renderer.render_preedit(
                &self.terminal,
                preedit,
                &mut buffer[..],
                width,
                height,
            );
        }
        if let Err(error) = buffer.present() {
            eprintln!("st-rust: could not present frame: {error}");
        }
    }

    fn input(&mut self, event: KeyEvent) {
        if event.state != ElementState::Pressed { return; }

        // FIX (correctness): handle Ctrl+Shift+C/V outside the `!repeat`
        // guard and ALWAYS return for these combos. Previously, key-repeat
        // fell through to key_bytes() and emitted 0x03/0x16 to the child.
        if self.modifiers.control_key() && self.modifiers.shift_key() {
            match &event.physical_key {
                PhysicalKey::Code(KeyCode::KeyC) => {
                    if !event.repeat { self.copy_selection_to_clipboard(); }
                    return;
                }
                PhysicalKey::Code(KeyCode::KeyV) => {
                    if !event.repeat { self.paste_clipboard(); }
                    return;
                }
                _ => {}
            }
        }

        if !event.repeat {
            if self.modifiers.control_key() && !self.modifiers.alt_key() {
                match &event.logical_key {
                    Key::Character(text) if text.as_str() == "+" || text.as_str() == "=" => {
                        self.change_font_size(Some(config::FONT_SIZE_STEP));
                        return;
                    }
                    Key::Character(text) if text.as_str() == "-" => {
                        self.change_font_size(Some(-config::FONT_SIZE_STEP));
                        return;
                    }
                    Key::Character(text) if text.as_str() == "0" => {
                        self.change_font_size(None);
                        return;
                    }
                    _ => {}
                }
            }
            if self.modifiers.shift_key()
                && matches!(&event.logical_key, Key::Named(NamedKey::Insert))
            {
                self.paste_primary();
                return;
            }
        }

        if self.modifiers.shift_key() {
            match &event.logical_key {
                Key::Named(NamedKey::PageUp) => {
                    let page = self.terminal.rows().saturating_sub(1) as isize;
                    self.terminal.scroll_view(page);
                    self.selection = None;
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::PageDown) => {
                    let page = self.terminal.rows().saturating_sub(1) as isize;
                    self.terminal.scroll_view(-page);
                    self.selection = None;
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Home) => {
                    self.terminal.scroll_view(isize::MAX);
                    self.selection = None;
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::End) => {
                    self.terminal.scroll_to_bottom();
                    self.selection = None;
                    self.request_redraw();
                    return;
                }
                _ => {}
            }
        }

        self.selection = None;
        self.autoscroll_direction = None;
        if self.terminal.scroll_to_bottom() { self.request_redraw(); }
        if let Some(bytes) = key_bytes(&event, self.modifiers, self.terminal.app_cursor_keys()) {
            self.pty.write(bytes);
        }
    }

    fn ensure_clipboard(&mut self) -> bool {
        if self.clipboard.is_none() {
            self.clipboard = Clipboard::new().ok();
        }
        self.clipboard.is_some()
    }

    fn copy_selection_to_primary(&mut self) {
        let Some(selection) = self.selection else { return; };
        let text = self.terminal.selection_text(selection);
        if text.is_empty() || !self.ensure_clipboard() { return; }
        if let Some(clipboard) = self.clipboard.as_mut() {
            if let Err(error) = clipboard
                .set()
                .clipboard(LinuxClipboardKind::Primary)
                .text(text)
            {
                eprintln!("st-rust: primary selection copy failed: {error}");
            }
        }
    }

    fn copy_selection_to_clipboard(&mut self) {
        let Some(selection) = self.selection else { return; };
        let text = self.terminal.selection_text(selection);
        if text.is_empty() || !self.ensure_clipboard() { return; }
        if let Some(clipboard) = self.clipboard.as_mut() {
            if let Err(error) = clipboard.set_text(text) {
                eprintln!("st-rust: clipboard copy failed: {error}");
            }
        }
    }

    fn paste_clipboard(&mut self) {
        if !self.ensure_clipboard() { return; }
        let text = self.clipboard.as_mut().and_then(|clipboard| clipboard.get_text().ok());
        if let Some(text) = text { self.paste_text(&text); }
    }

    fn paste_primary(&mut self) {
        if !self.ensure_clipboard() { return; }
        let text = self.clipboard.as_mut().and_then(|clipboard| {
            clipboard.get().clipboard(LinuxClipboardKind::Primary).text().ok()
        });
        if let Some(text) = text { self.paste_text(&text); }
    }

    fn process_osc52_requests(&mut self) {
        for request in self.terminal.take_clipboard_requests() {
            match request {
                ClipboardRequest::Set { selection, text } if self.osc52_policy.allows_write() => {
                    if !self.ensure_clipboard() { continue; }
                    let Some(clipboard) = self.clipboard.as_mut() else { continue; };
                    let result = match selection {
                        ClipboardSelection::Clipboard => clipboard.set_text(text),
                        ClipboardSelection::Primary => clipboard
                            .set()
                            .clipboard(LinuxClipboardKind::Primary)
                            .text(text),
                    };
                    if let Err(error) = result {
                        eprintln!("st-rust: OSC 52 clipboard write failed: {error}");
                    }
                }
                ClipboardRequest::Get { selection } if self.osc52_policy.allows_read() => {
                    let text = if self.ensure_clipboard() {
                        self.clipboard.as_mut().and_then(|clipboard| match selection {
                            ClipboardSelection::Clipboard => clipboard.get_text().ok(),
                            ClipboardSelection::Primary => clipboard
                                .get()
                                .clipboard(LinuxClipboardKind::Primary)
                                .text()
                                .ok(),
                        })
                    } else {
                        None
                    };
                    self.pty.write(osc52_response(selection, text.as_deref().unwrap_or_default()));
                }
                ClipboardRequest::Get { selection } => {
                    self.pty.write(osc52_response(selection, ""));
                }
                ClipboardRequest::Set { .. } => {}
            }
        }
    }

    fn paste_text(&mut self, text: &str) {
        let bytes = bounded_paste_payload(text, self.terminal.bracketed_paste());
        if bytes.is_empty() { return; }
        self.selection = None;
        self.autoscroll_direction = None;
        self.terminal.scroll_to_bottom();
        self.pty.write(bytes);
        self.request_redraw();
    }

    fn start_selection(&mut self) {
        let point = self.mouse_cell();
        let now = Instant::now();
        let click_count = self.last_click
            .filter(|(at, previous, _)| {
                now.duration_since(*at) <= Duration::from_millis(500)
                    && previous.1 == point.1
                    && previous.0.abs_diff(point.0) <= 1
            })
            .map(|(_, _, count)| count.saturating_add(1).min(3))
            .unwrap_or(1);
        self.last_click = Some((now, point, click_count));
        self.selection_mode = match click_count {
            2 => SelectionMode::Word,
            3.. => SelectionMode::Line,
            _ => SelectionMode::Character,
        };
        self.selection_anchor = point;
        self.selection = Some(self.selection_for_point(point));
        self.selection_dragging = true;
        self.autoscroll_direction = None;
        self.request_redraw();
    }

    fn selection_for_point(&self, point: (usize, usize)) -> Selection {
        selection_for_gesture(&self.terminal, self.selection_anchor, point, self.selection_mode)
    }

    fn update_selection(&mut self) {
        if !self.selection_dragging { return; }
        let point = self.mouse_cell();
        self.selection = Some(self.selection_for_point(point));
        self.request_redraw();
    }

    fn finish_selection(&mut self) {
        if !self.selection_dragging { return; }
        self.selection_dragging = false;
        self.autoscroll_direction = None;
        self.copy_selection_to_primary();
        self.request_redraw();
    }

    fn autoscroll_tick(&mut self) {
        if !self.selection_dragging {
            self.autoscroll_direction = None;
            return;
        }
        let Some(direction) = self.autoscroll_direction else { return; };
        let old_offset = self.terminal.view_offset();
        if !self.terminal.scroll_view(direction) {
            self.autoscroll_direction = None;
            return;
        }
        let new_offset = self.terminal.view_offset();
        let delta = new_offset as isize - old_offset as isize;
        let shifted_anchor = (self.selection_anchor.1 as isize + delta)
            .clamp(0, self.terminal.rows().saturating_sub(1) as isize) as usize;
        self.selection_anchor.1 = shifted_anchor;
        let active_row = if direction > 0 { 0 } else { self.terminal.rows() - 1 };
        let point = (self.mouse_cell().0, active_row);
        self.selection = Some(self.selection_for_point(point));
        self.request_redraw();
    }

    fn mouse_cell(&self) -> (usize, usize) {
        let (cell_width, cell_height) = self.renderer.cell_size();
        let x = (self.cursor_position.0 - config::BORDER_PX as f64).max(0.0);
        let y = (self.cursor_position.1 - config::BORDER_PX as f64).max(0.0);
        let col = (x / cell_width.max(1) as f64).floor() as usize;
        let row = (y / cell_height.max(1) as f64).floor() as usize;
        (col.min(self.terminal.cols() - 1), row.min(self.terminal.rows() - 1))
    }

    fn mouse_modifiers(&self, button: u8) -> u8 {
        button
            | (if self.modifiers.shift_key() { 4 } else { 0 })
            | (if self.modifiers.alt_key() { 8 } else { 0 })
            | (if self.modifiers.control_key() { 16 } else { 0 })
    }

    fn send_mouse_report(&self, code: u8, release: bool, motion: bool) {
        let (col, row) = self.mouse_cell();
        if let Some(report) = self.terminal.report_mouse(self.mouse_modifiers(code), col, row, release, motion) {
            self.pty.write(report);
        }
    }

    fn mouse_button(&mut self, state: ElementState, button: MouseButton) {
        if button == MouseButton::Left
            && state == ElementState::Released
            && self.selection_dragging
        {
            self.finish_selection();
            return;
        }
        let tracking = self.terminal.mouse_tracking();
        let local_handling = tracking == MouseTracking::Disabled || self.modifiers.shift_key();
        if !local_handling {
            let Some(code) = mouse_button_code(button) else { return; };
            let index = code as usize;
            let Some(&was_pressed) = self.pressed_mouse_buttons.get(index) else { return; };
            let is_pressed = state == ElementState::Pressed;
            self.pressed_mouse_buttons[index] = is_pressed;
            if was_pressed == is_pressed { return; }
            match tracking {
                MouseTracking::X10 if state == ElementState::Pressed => self.send_mouse_report(code, false, false),
                MouseTracking::X10 => {}
                _ => self.send_mouse_report(code, state == ElementState::Released, false),
            }
            return;
        }
        match (button, state) {
            (MouseButton::Left, ElementState::Pressed) => self.start_selection(),
            (MouseButton::Left, ElementState::Released) => self.finish_selection(),
            (MouseButton::Middle, ElementState::Pressed) => self.paste_primary(),
            _ => {}
        }
    }

    fn mouse_motion(&mut self) {
        if self.selection_dragging {
            self.update_selection();
            return;
        }
        let tracking = self.terminal.mouse_tracking();
        if self.modifiers.shift_key() { return; }
        let code = self.pressed_mouse_buttons.iter().position(|pressed| *pressed).map(|index| index as u8);
        match tracking {
            MouseTracking::ButtonEvent if code.is_some() => self.send_mouse_report(code.unwrap_or(3), false, true),
            MouseTracking::AnyEvent => self.send_mouse_report(code.unwrap_or(3), false, true),
            _ => {}
        }
    }

    fn mouse_wheel(&mut self, delta: MouseScrollDelta) {
        let delta_lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => y as f64,
            MouseScrollDelta::PixelDelta(position) => {
                position.y / self.renderer.cell_size().1.max(1) as f64
            }
        };
        if !delta_lines.is_finite() || delta_lines == 0.0 { return; }
        self.wheel_accumulator = (self.wheel_accumulator + delta_lines).clamp(-64.0, 64.0);
        let whole_lines = self.wheel_accumulator.trunc() as isize;
        if whole_lines == 0 { return; }
        self.wheel_accumulator -= whole_lines as f64;
        let steps = whole_lines.clamp(-16, 16);
        if self.terminal.mouse_tracking() != MouseTracking::Disabled && !self.modifiers.shift_key() {
            let code = if steps > 0 { 64 } else { 65 };
            for _ in 0..steps.unsigned_abs() {
                self.send_mouse_report(code, false, false);
            }
        } else if self.terminal.scroll_view(steps.saturating_mul(3)) {
            self.selection = None;
            self.request_redraw();
        }
    }
}

impl ApplicationHandler<UiEvent> for StRustApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() { return; }
        let (cell_width, cell_height) = self.renderer.cell_size();
        let border = config::BORDER_PX.saturating_mul(2);
        let window_width = config::DEFAULT_COLS.saturating_mul(cell_width).saturating_add(border);
        let window_height = config::DEFAULT_ROWS.saturating_mul(cell_height).saturating_add(border);
        let attributes = Window::default_attributes()
            .with_title(config::APP_NAME)
            .with_inner_size(LogicalSize::new(window_width as f64, window_height as f64))
            .with_min_inner_size(LogicalSize::new(
                2.0 * cell_width as f64 + 2.0 * config::BORDER_PX as f64,
                2.0 * cell_height as f64 + 2.0 * config::BORDER_PX as f64,
            ));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                eprintln!("st-rust: could not create window: {error}");
                event_loop.exit();
                return;
            }
        };
        let mut surface = match Surface::new(&self.context, window.clone()) {
            Ok(surface) => surface,
            Err(error) => {
                eprintln!("st-rust: could not create software surface: {error}");
                event_loop.exit();
                return;
            }
        };
        window.set_ime_allowed(true);
        let size = window.inner_size();
        if let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            if let Err(error) = surface.resize(width, height) {
                eprintln!("st-rust: could not size software surface: {error}");
            }
        }
        self.sync_size(size.width, size.height);
        self.surface = Some(surface);
        self.window = Some(window);
        self.request_redraw();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self.window.as_ref().map(|window| window.id()) != Some(window_id) { return; }
        match event {
            WindowEvent::CloseRequested => {
                self.pty.terminate();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                if let Some(surface) = self.surface.as_mut() {
                    if let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
                        if let Err(error) = surface.resize(width, height) {
                            eprintln!("st-rust: surface resize failed: {error}");
                        }
                    }
                }
                self.sync_size(size.width, size.height);
                self.request_redraw();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
            }
            WindowEvent::KeyboardInput { event, .. } => self.input(event),
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_position = (position.x, position.y);
                if self.selection_dragging {
                    let top = config::BORDER_PX as f64;
                    let bottom = top + self.terminal.rows() as f64 * self.renderer.cell_size().1 as f64;
                    self.autoscroll_direction = if position.y < top { Some(1) }
                        else if position.y >= bottom { Some(-1) }
                        else { None };
                    if self.autoscroll_direction.is_none() { self.update_selection(); }
                } else {
                    self.mouse_motion();
                }
            }
            WindowEvent::CursorLeft { .. } => {
                if self.selection_dragging {
                    let top = config::BORDER_PX as f64;
                    let bottom = top + self.terminal.rows() as f64 * self.renderer.cell_size().1 as f64;
                    let edge = self.renderer.cell_size().1 as f64;
                    self.autoscroll_direction = if self.cursor_position.1 <= top + edge { Some(1) }
                        else if self.cursor_position.1 >= bottom - edge { Some(-1) }
                        else { None };
                }
            }
            WindowEvent::CursorEntered { .. } => {
                self.autoscroll_direction = None;
            }
            WindowEvent::MouseInput { state, button, .. } => self.mouse_button(state, button),
            WindowEvent::MouseWheel { delta, .. } => self.mouse_wheel(delta),
            WindowEvent::Ime(Ime::Preedit(mut text, _)) => {
                const MAX_IME_PREEDIT_BYTES: usize = 4 * 1024;
                if text.len() > MAX_IME_PREEDIT_BYTES {
                    let mut end = MAX_IME_PREEDIT_BYTES;
                    // FIX (hardening): saturating step, consistent with paste.
                    while !text.is_char_boundary(end) { end = end.saturating_sub(1); }
                    text.truncate(end);
                }
                self.ime_preedit = if text.is_empty() { None } else { Some(text) };
                self.request_redraw();
            }
            WindowEvent::Ime(Ime::Commit(mut text)) => {
                self.ime_preedit = None;
                if text.len() > config::MAX_PASTE_BYTES {
                    let mut end = config::MAX_PASTE_BYTES;
                    while !text.is_char_boundary(end) { end = end.saturating_sub(1); }
                    text.truncate(end);
                }
                self.terminal.scroll_to_bottom();
                self.pty.write(text.into_bytes());
                self.request_redraw();
            }
            WindowEvent::Ime(Ime::Enabled) => {}
            WindowEvent::Ime(Ime::Disabled) => {
                self.ime_preedit = None;
                self.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                self.draw();
                if let Some(window) = &self.window {
                    window.set_title(self.terminal.title());
                }
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    self.ime_preedit = None;
                }
                self.cursor_blink_on = true;
                self.next_cursor_blink = Instant::now()
                    + Duration::from_millis(config::CURSOR_BLINK_INTERVAL_MS);
                if !focused {
                    self.pressed_mouse_buttons.fill(false);
                    self.finish_selection();
                }
                self.request_redraw();
            }
            _ => {}
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: UiEvent) {
        match event {
            UiEvent::PtyOutputReady => {
                for bytes in self.pty.take_output() {
                    self.parser.advance(&mut self.terminal, &bytes);
                    self.send_responses();
                    self.process_osc52_requests();
                }
                // Refresh the blink cache once per output batch, not per loop.
                self.blink_text_present = self.terminal.has_visible_blinking_text();
                if let Some(window) = &self.window { window.set_title(self.terminal.title()); }
                self.request_redraw_coalesced();
            }
            UiEvent::PtyExit(message) => {
                self.exit_message = Some(message.clone());
                if let Some(window) = &self.window {
                    window.set_title(&format!("{} — {}", config::APP_NAME, message));
                }
                self.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let mut next_wakeup: Option<Instant> = None;

        // Frame pacing: flush a coalesced output redraw at the frame deadline.
        if self.redraw_pending {
            let deadline = self.last_frame
                + Duration::from_millis(config::MIN_FRAME_INTERVAL_MS);
            if now >= deadline {
                self.redraw_pending = false;
                self.request_redraw();
            } else {
                next_wakeup = Some(next_wakeup.map(|d| d.min(deadline)).unwrap_or(deadline));
            }
        }

        if self.selection_dragging && self.autoscroll_direction.is_some() {
            self.autoscroll_tick();
            if self.autoscroll_direction.is_some() {
                let deadline = now + Duration::from_millis(50);
                next_wakeup = Some(next_wakeup.map(|d| d.min(deadline)).unwrap_or(deadline));
            }
        }

        // FIX (CPU): use the cached blink scan instead of rescanning the
        // viewport on every event-loop iteration.
        let should_animate_blink = self.focused
            && self.terminal.view_offset() == 0
            && ((self.terminal.cursor_visible() && self.terminal.cursor_blinking())
                || self.blink_text_present);
        if should_animate_blink {
            if now >= self.next_cursor_blink {
                self.cursor_blink_on = !self.cursor_blink_on;
                self.next_cursor_blink = now
                    + Duration::from_millis(config::CURSOR_BLINK_INTERVAL_MS);
                self.request_redraw();
            }
            next_wakeup = Some(next_wakeup
                .map(|deadline| deadline.min(self.next_cursor_blink))
                .unwrap_or(self.next_cursor_blink));
        } else {
            self.cursor_blink_on = true;
        }

        if let Some(deadline) = next_wakeup {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        self.pty.terminate();
        if let Some(message) = &self.exit_message { eprintln!("st-rust: {message}"); }
    }
}

fn selection_for_gesture(
    terminal: &Terminal,
    anchor: (usize, usize),
    point: (usize, usize),
    mode: SelectionMode,
) -> Selection {
    match mode {
        SelectionMode::Character => Selection::new(anchor, point),
        SelectionMode::Word => {
            let (anchor_start, anchor_end) = terminal.word_bounds(anchor);
            let (point_start, point_end) = terminal.word_bounds(point);
            if (anchor.1, anchor.0) <= (point.1, point.0) {
                Selection::new(anchor_start, point_end)
            } else {
                Selection::new(anchor_end, point_start)
            }
        }
        SelectionMode::Line => {
            let anchor_row = anchor.1.min(terminal.rows() - 1);
            let point_row = point.1.min(terminal.rows() - 1);
            if anchor_row <= point_row {
                Selection::new((0, anchor_row), (terminal.cols() - 1, point_row))
            } else {
                Selection::new((terminal.cols() - 1, anchor_row), (0, point_row))
            }
        }
    }
}

fn osc52_response(selection: ClipboardSelection, text: &str) -> Vec<u8> {
    let mut end = text.len().min(config::MAX_OSC52_BYTES);
    while !text.is_char_boundary(end) { end = end.saturating_sub(1); }
    let input = text.get(..end).unwrap_or_default().as_bytes();
    // FIX (perf): base64 expands by 4/3; allocate the exact encoded size plus
    // the OSC wrapper instead of under-allocating and reallocating ~64 KB.
    let encoded_len = input.len().div_ceil(3).saturating_mul(4);
    let mut response = Vec::with_capacity(encoded_len.saturating_add(16));
    response.extend_from_slice(b"\x1b]52;");
    response.push(match selection {
        ClipboardSelection::Clipboard => b'c',
        ClipboardSelection::Primary => b'p',
    });
    response.push(b';');
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in input.chunks(3) {
        let a = chunk[0] as usize;
        let b = chunk.get(1).copied().unwrap_or(0) as usize;
        let c = chunk.get(2).copied().unwrap_or(0) as usize;
        response.push(TABLE[a >> 2]);
        response.push(TABLE[((a & 0x03) << 4) | (b >> 4)]);
        response.push(if chunk.len() > 1 { TABLE[((b & 0x0f) << 2) | (c >> 6)] } else { b'=' });
        response.push(if chunk.len() > 2 { TABLE[c & 0x3f] } else { b'=' });
    }
    response.extend_from_slice(b"\x1b\\");
    response
}

fn bounded_paste_payload(text: &str, bracketed: bool) -> Vec<u8> {
    let mut end = text.len().min(config::MAX_PASTE_BYTES);
    while !text.is_char_boundary(end) { end = end.saturating_sub(1); }
    if end == 0 { return Vec::new(); }
    let paste = text.get(..end).unwrap_or_default();
    let mut bytes = Vec::with_capacity(paste.len().saturating_add(if bracketed { 12 } else { 0 }));
    if bracketed { bytes.extend_from_slice(b"\x1b[200~"); }
    bytes.extend_from_slice(paste.as_bytes());
    if bracketed { bytes.extend_from_slice(b"\x1b[201~"); }
    bytes
}

fn mouse_button_code(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => None,
    }
}

fn key_bytes(event: &KeyEvent, modifiers: ModifiersState, app_cursor: bool) -> Option<Vec<u8>> {
    let control = modifiers.control_key();
    let alt = modifiers.alt_key();
    let shift = modifiers.shift_key();
    let mut bytes = match &event.logical_key {
        Key::Named(NamedKey::Enter) => b"\r".to_vec(),
        // Ctrl+Backspace is conventionally ^H so shells can bind it to
        // backward-kill-word; plain Backspace stays DEL (0x7f).
        Key::Named(NamedKey::Backspace) if control => vec![0x08],
        Key::Named(NamedKey::Backspace) => vec![0x7f],
        Key::Named(NamedKey::Tab) if shift => b"\x1b[Z".to_vec(),
        Key::Named(NamedKey::Tab) => b"\t".to_vec(),
        Key::Named(NamedKey::Escape) => vec![0x1b],
        Key::Named(NamedKey::ArrowUp) => if app_cursor { b"\x1bOA".to_vec() } else { b"\x1b[A".to_vec() },
        Key::Named(NamedKey::ArrowDown) => if app_cursor { b"\x1bOB".to_vec() } else { b"\x1b[B".to_vec() },
        Key::Named(NamedKey::ArrowRight) => if app_cursor { b"\x1bOC".to_vec() } else { b"\x1b[C".to_vec() },
        Key::Named(NamedKey::ArrowLeft) => if app_cursor { b"\x1bOD".to_vec() } else { b"\x1b[D".to_vec() },
        Key::Named(NamedKey::Home) => b"\x1b[H".to_vec(),
        Key::Named(NamedKey::End) => b"\x1b[F".to_vec(),
        Key::Named(NamedKey::Insert) => b"\x1b[2~".to_vec(),
        // xterm modifier encoding: 1 + shift(1) + alt(2) + ctrl(4). Without
        // this, Ctrl+Delete / Alt+Delete (delete-word) sent a plain Delete.
        Key::Named(NamedKey::Delete) if shift || alt || control => {
            let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(control);
            format!("\x1b[3;{modifier}~").into_bytes()
        }
        Key::Named(NamedKey::Delete) => b"\x1b[3~".to_vec(),
        Key::Named(NamedKey::PageUp) => b"\x1b[5~".to_vec(),
        Key::Named(NamedKey::PageDown) => b"\x1b[6~".to_vec(),
        Key::Named(NamedKey::F1) => b"\x1bOP".to_vec(),
        Key::Named(NamedKey::F2) => b"\x1bOQ".to_vec(),
        Key::Named(NamedKey::F3) => b"\x1bOR".to_vec(),
        Key::Named(NamedKey::F4) => b"\x1bOS".to_vec(),
        Key::Character(text) if control => {
            let mut out = Vec::new();
            for ch in text.chars() {
                let code = match ch.to_ascii_uppercase() {
                    '@' | ' ' => Some(0),
                    'A'..='Z' => Some((ch.to_ascii_uppercase() as u8) - b'@'),
                    '[' => Some(0x1b),
                    '\\' => Some(0x1c),
                    ']' => Some(0x1d),
                    '^' => Some(0x1e),
                    '_' => Some(0x1f),
                    '?' => Some(0x7f),
                    _ => None,
                };
                if let Some(code) = code { out.push(code); }
            }
            out
        }
        _ if !control => event.text.as_ref().map(|text| text.to_string().into_bytes()).unwrap_or_default(),
        _ => Vec::new(),
    };
    if bytes.is_empty() { return None; }
    // Delete already carries Alt in its modifier parameter; do not also
    // prefix ESC, which would send a spurious extra escape.
    if alt && !matches!(event.logical_key, Key::Named(NamedKey::Delete)) {
        bytes.insert(0, 0x1b);
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_click_selection_expands_to_word_in_both_directions() {
        let mut terminal = Terminal::new(16, 2);
        for ch in "one two".chars() { terminal.put_char(ch); }
        let forward = selection_for_gesture(&terminal, (1, 0), (5, 0), SelectionMode::Word);
        let reverse = selection_for_gesture(&terminal, (5, 0), (1, 0), SelectionMode::Word);
        assert_eq!(forward.bounds(), ((0, 0), (0, 6)));
        assert_eq!(reverse.bounds(), forward.bounds());
    }

    #[test]
    fn triple_click_selection_expands_to_full_rows() {
        let terminal = Terminal::new(12, 4);
        let selection = selection_for_gesture(&terminal, (4, 1), (2, 3), SelectionMode::Line);
        assert_eq!(selection.bounds(), ((1, 0), (3, 11)));
    }

    #[test]
    fn osc52_policy_is_opt_in_and_distinguishes_read_access() {
        assert!(!Osc52Policy::Disabled.allows_write());
        assert!(!Osc52Policy::Disabled.allows_read());
        assert!(Osc52Policy::Write.allows_write());
        assert!(!Osc52Policy::Write.allows_read());
        assert!(Osc52Policy::ReadWrite.allows_write());
        assert!(Osc52Policy::ReadWrite.allows_read());
    }

    #[test]
    fn osc52_response_encodes_utf8_and_selection_target() {
        assert_eq!(osc52_response(ClipboardSelection::Clipboard, "Hello"), b"\x1b]52;c;SGVsbG8=\x1b\\".to_vec());
        assert_eq!(osc52_response(ClipboardSelection::Primary, ""), b"\x1b]52;p;\x1b\\".to_vec());
    }

    #[test]
    fn osc52_response_capacity_matches_encoded_size() {
        // Regression: capacity must cover the 4/3 base64 expansion so the
        // response buffer does not reallocate for large clipboard reads.
        let text = "a".repeat(config::MAX_OSC52_BYTES);
        let response = osc52_response(ClipboardSelection::Clipboard, &text);
        let input_len = text.len();
        let expected_encoded = input_len.div_ceil(3) * 4;
        assert!(response.len() >= expected_encoded);
        assert!(response.capacity() >= expected_encoded);
    }

    #[test]
    fn bracketed_paste_payload_has_xterm_wrappers_only_when_enabled() {
        assert_eq!(bounded_paste_payload("hello", false), b"hello".to_vec());
        assert_eq!(bounded_paste_payload("hello", true), b"\x1b[200~hello\x1b[201~".to_vec());
    }

    #[test]
    fn paste_payload_truncation_preserves_utf8_boundaries() {
        let text = "界".repeat(config::MAX_PASTE_BYTES / 3 + 1);
        let payload = bounded_paste_payload(&text, false);
        assert!(payload.len() <= config::MAX_PASTE_BYTES);
        assert!(std::str::from_utf8(&payload).is_ok());
    }

    #[test]
    fn maps_only_the_three_x10_button_codes() {
        assert_eq!(mouse_button_code(MouseButton::Left), Some(0));
        assert_eq!(mouse_button_code(MouseButton::Middle), Some(1));
        assert_eq!(mouse_button_code(MouseButton::Right), Some(2));
        assert_eq!(mouse_button_code(MouseButton::Back), None);
        assert_eq!(mouse_button_code(MouseButton::Forward), None);
        assert_eq!(mouse_button_code(MouseButton::Other(6)), None);
    }
}