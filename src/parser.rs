use crate::config;
use crate::terminal::{ClipboardSelection, Terminal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    IgnoredOsc,
    IgnoredOscEscape,
    IgnoredString,
    IgnoredStringEscape,
    CharsetG0,
    CharsetG1,
}

/// Bounded VT-style byte parser. It accepts arbitrary PTY chunk boundaries,
/// validates UTF-8 before creating `char`s, and caps CSI/OSC allocations.
pub struct VtParser {
    state: State,
    utf8: Vec<u8>,
    utf8_expected: usize,
    params: Vec<Option<u16>>,
    // Colon-separated CSI subparameters are retained per top-level parameter.
    // The first item mirrors `params` for existing CSI dispatch paths.
    colon_params: Vec<Option<Vec<Option<u16>>>>,
    current_subparams: Vec<Option<u16>>,
    current_has_colon: bool,
    current_param: u32,
    has_current_param: bool,
    private_prefix: Option<u8>,
    intermediates: Vec<u8>,
    csi_overflow: bool,
    osc: Vec<u8>,
    g0_dec_special: bool,
    g1_dec_special: bool,
    use_g1: bool,
}

impl Default for VtParser {
    fn default() -> Self { Self::new() }
}

impl VtParser {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            utf8: Vec::with_capacity(4),
            utf8_expected: 0,
            params: Vec::with_capacity(8),
            colon_params: Vec::with_capacity(8),
            current_subparams: Vec::new(),
            current_has_colon: false,
            current_param: 0,
            has_current_param: false,
            private_prefix: None,
            intermediates: Vec::with_capacity(2),
            csi_overflow: false,
            osc: Vec::with_capacity(128),
            g0_dec_special: false,
            g1_dec_special: false,
            use_g1: false,
        }
    }

    pub fn advance(&mut self, terminal: &mut Terminal, bytes: &[u8]) {
        for &byte in bytes { self.advance_byte(terminal, byte); }
    }

    fn advance_byte(&mut self, terminal: &mut Terminal, byte: u8) {
        if self.state == State::Ground && !self.utf8.is_empty() {
            if byte & 0xc0 == 0x80 {
                self.utf8.push(byte);
                if self.utf8.len() == self.utf8_expected { self.finish_utf8(terminal); }
                return;
            }
            self.utf8.clear();
            self.utf8_expected = 0;
            terminal.put_char('\u{fffd}');
            self.advance_byte(terminal, byte);
            return;
        }

        match self.state {
            State::Ground => self.ground(terminal, byte),
            State::Escape => self.escape(terminal, byte),
            State::Csi => self.csi(terminal, byte),
            State::Osc => self.osc(terminal, byte),
            State::OscEscape => {
                if byte == b'\\' || byte == 0x07 {
                    self.finish_osc(terminal);
                } else {
                    if self.osc.len().saturating_add(2) <= config::MAX_OSC_BYTES {
                        self.osc.push(0x1b);
                        self.osc.push(byte);
                        self.state = State::Osc;
                    } else {
                        self.osc.clear();
                        self.state = State::IgnoredOsc;
                    }
                }
            }
            State::IgnoredOsc => match byte {
                0x07 => self.state = State::Ground,
                0x1b => self.state = State::IgnoredOscEscape,
                _ => {}
            },
            State::IgnoredOscEscape => {
                self.state = if byte == b'\\' || byte == 0x07 {
                    State::Ground
                } else {
                    State::IgnoredOsc
                };
            }
            State::IgnoredString => {
                if byte == 0x1b { self.state = State::IgnoredStringEscape; }
            }
            State::IgnoredStringEscape => {
                self.state = if byte == b'\\' { State::Ground } else { State::IgnoredString };
            }
            State::CharsetG0 => {
                self.g0_dec_special = byte == b'0';
                self.state = State::Ground;
            }
            State::CharsetG1 => {
                self.g1_dec_special = byte == b'0';
                self.state = State::Ground;
            }
        }
    }

    fn ground(&mut self, terminal: &mut Terminal, byte: u8) {
        match byte {
            0x00 | 0x07 => {} // NUL, bell
            0x0e => self.use_g1 = true,  // SO: invoke G1 into GL
            0x0f => self.use_g1 = false, // SI: invoke G0 into GL
            0x08 => terminal.backspace(),
            0x09 => terminal.tab(),
            0x0a..=0x0c => terminal.linefeed(),
            0x0d => terminal.carriage_return(),
            0x1b => self.state = State::Escape,
            0x20..=0x7e => {
                let is_dec_special = if self.use_g1 { self.g1_dec_special } else { self.g0_dec_special };
                terminal.put_char(map_dec_special(byte, is_dec_special));
            },
            0x7f => {},
            0xc2..=0xdf => self.start_utf8(byte, 2),
            0xe0..=0xef => self.start_utf8(byte, 3),
            0xf0..=0xf4 => self.start_utf8(byte, 4),
            0x80..=0xbf | 0xf5..=0xff => terminal.put_char('\u{fffd}'),
            _ => {},
        }
    }

    fn start_utf8(&mut self, byte: u8, expected: usize) {
        self.utf8.clear();
        self.utf8.push(byte);
        self.utf8_expected = expected;
    }

    fn finish_utf8(&mut self, terminal: &mut Terminal) {
        match std::str::from_utf8(&self.utf8) {
            Ok(text) => for ch in text.chars() { terminal.put_char(ch); },
            Err(_) => terminal.put_char('\u{fffd}'),
        }
        self.utf8.clear();
        self.utf8_expected = 0;
    }

    fn escape(&mut self, terminal: &mut Terminal, byte: u8) {
        self.state = State::Ground;
        match byte {
            b'[' => self.begin_csi(),
            b']' => { self.osc.clear(); self.state = State::Osc; }
            b'P' | b'X' | b'^' | b'_' => self.state = State::IgnoredString,
            b'D' => terminal.linefeed(), // IND
            b'E' => { terminal.carriage_return(); terminal.linefeed(); }
            b'M' => terminal.reverse_index(), // RI
            b'H' => terminal.set_tab_stop(), // HTS
            b'7' => terminal.save_cursor(),
            b'8' => terminal.restore_cursor(),
            b'c' => {
                terminal.reset();
                self.g0_dec_special = false;
                self.g1_dec_special = false;
                self.use_g1 = false;
                self.utf8.clear();
                self.utf8_expected = 0;
            },
            b'(' => self.state = State::CharsetG0,
            b')' => self.state = State::CharsetG1,
            b'=' | b'>' => {},
            0x1b => self.state = State::Escape,
            _ => {},
        }
    }

    fn begin_csi(&mut self) {
        self.params.clear();
        self.colon_params.clear();
        self.current_subparams.clear();
        self.current_has_colon = false;
        self.current_param = 0;
        self.has_current_param = false;
        self.private_prefix = None;
        self.intermediates.clear();
        self.csi_overflow = false;
        self.state = State::Csi;
    }

    fn csi(&mut self, terminal: &mut Terminal, byte: u8) {
        match byte {
            0x30..=0x39 if self.intermediates.is_empty() => {
                self.has_current_param = true;
                self.current_param = self.current_param
                    .saturating_mul(10)
                    .saturating_add((byte - b'0') as u32)
                    .min(config::MAX_CSI_VALUE as u32);
            }
            b';' if self.intermediates.is_empty() => self.push_param(),
            b':' if self.intermediates.is_empty() => self.push_subparam(),
            b'?' | b'>' if self.params.is_empty() && !self.has_current_param && self.private_prefix.is_none() => {
                self.private_prefix = Some(byte);
            }
            0x20..=0x2f => {
                if self.intermediates.len() < 4 { self.intermediates.push(byte); }
                else { self.csi_overflow = true; }
            }
            0x40..=0x7e => {
                self.finish_params();
                if !self.csi_overflow {
                    terminal.dispatch_csi_with_subparams(
                        &self.params,
                        &self.colon_params,
                        &self.intermediates,
                        self.private_prefix,
                        byte,
                    );
                }
                self.state = State::Ground;
            }
            0x18 | 0x1a => self.state = State::Ground,
            0x1b => self.state = State::Escape,
            0x00..=0x1f => {},
            _ => self.csi_overflow = true,
        }
        if self.params.len() > config::MAX_CSI_PARAMS {
            self.csi_overflow = true;
            self.params.truncate(config::MAX_CSI_PARAMS);
        }
    }

    fn push_subparam(&mut self) {
        if self.current_subparams.len() >= config::MAX_CSI_SUBPARAMS.saturating_sub(1) {
            self.csi_overflow = true;
            return;
        }
        if !self.current_has_colon {
            self.current_subparams = Vec::with_capacity(config::MAX_CSI_SUBPARAMS);
            self.current_has_colon = true;
        }
        self.current_subparams.push(
            if self.has_current_param { Some(self.current_param as u16) } else { None },
        );
        self.current_param = 0;
        self.has_current_param = false;
    }

    fn push_param(&mut self) {
        if self.params.len() >= config::MAX_CSI_PARAMS {
            self.csi_overflow = true;
            return;
        }
        // Preserve colon groups only when present. Ordinary semicolon CSI
        // sequences do not allocate one nested vector per parameter.
        let last = if self.has_current_param { Some(self.current_param as u16) } else { None };
        let colon_group = if self.current_has_colon {
            let mut parts = std::mem::take(&mut self.current_subparams);
            parts.push(last);
            Some(parts)
        } else {
            None
        };
        let primary = colon_group
            .as_ref()
            .and_then(|parts| parts.first().copied())
            .unwrap_or(last);
        self.params.push(primary);
        self.colon_params.push(colon_group);
        self.current_subparams.clear();
        self.current_has_colon = false;
        self.current_param = 0;
        self.has_current_param = false;
    }

    fn finish_params(&mut self) {
        if self.has_current_param || !self.params.is_empty() || self.current_has_colon {
            self.push_param();
        }
    }

    fn osc(&mut self, terminal: &mut Terminal, byte: u8) {
        match byte {
            0x07 => self.finish_osc(terminal),
            0x1b => self.state = State::OscEscape,
            0x18 | 0x1a => { self.osc.clear(); self.state = State::Ground; }
            _ if self.osc.len() < config::MAX_OSC_BYTES => self.osc.push(byte),
            _ => { self.osc.clear(); self.state = State::IgnoredOsc; }
        }
    }

    fn finish_osc(&mut self, terminal: &mut Terminal) {
        let mut parts = self.osc.splitn(3, |byte| *byte == b';');
        let command = parts.next().unwrap_or_default();
        let target = parts.next();
        let payload = parts.next();
        if command == b"0" || command == b"2" {
            if let Some(value) = target {
                let value = String::from_utf8_lossy(value);
                terminal.set_title(&value);
            }
        } else if command == b"52" {
            if let (Some(target), Some(payload)) = (target, payload) {
                if let Some(selection) = parse_clipboard_selection(target) {
                    if payload == b"?" {
                        terminal.request_clipboard_get(selection);
                    } else if let Some(decoded) = base64_decode(payload, config::MAX_OSC52_BYTES) {
                        if let Ok(text) = String::from_utf8(decoded) {
                            terminal.request_clipboard_set(selection, text);
                        }
                    }
                }
            }
        }
        self.osc.clear();
        self.state = State::Ground;
    }
}

fn parse_clipboard_selection(target: &[u8]) -> Option<ClipboardSelection> {
    if target == b"c" { Some(ClipboardSelection::Clipboard) }
    else if target == b"p" { Some(ClipboardSelection::Primary) }
    else { None }
}

/// Strict RFC 4648 base64 decoder. Invalid padding, non-alphabet bytes, and
/// decoded data beyond `limit` are rejected without partial clipboard updates.
fn base64_decode(input: &[u8], limit: usize) -> Option<Vec<u8>> {
    if input.is_empty() { return Some(Vec::new()); }
    if input.len() % 4 != 0 { return None; }
    let maximum = input.len().checked_div(4)?.checked_mul(3)?;
    if maximum > limit.saturating_add(2) { return None; }
    let mut output = Vec::with_capacity(maximum.min(limit));
    let chunks = input.chunks_exact(4);
    let chunk_count = chunks.len();
    for (index, chunk) in chunks.enumerate() {
        let last = index + 1 == chunk_count;
        let a = base64_value(chunk[0])? as u32;
        let b = base64_value(chunk[1])? as u32;
        let c_padding = chunk[2] == b'=';
        let d_padding = chunk[3] == b'=';
        if c_padding {
            if !last || !d_padding || (b & 0x0f) != 0 { return None; }
            output.push(((a << 2) | (b >> 4)) as u8);
        } else {
            let c = base64_value(chunk[2])? as u32;
            output.push(((a << 2) | (b >> 4)) as u8);
            output.push(((b << 4) | (c >> 2)) as u8);
            if d_padding {
                if !last || (c & 0x03) != 0 { return None; }
            } else {
                let d = base64_value(chunk[3])? as u32;
                output.push(((c << 6) | d) as u8);
            }
        }
        if output.len() > limit { return None; }
    }
    Some(output)
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}


/// Translate the VT100 DEC Special Graphics character set (designator `0`).
/// Bytes outside the documented graphics range remain unchanged.
fn map_dec_special(byte: u8, enabled: bool) -> char {
    if !enabled {
        return byte as char;
    }
    match byte {
        b'_' => ' ',
        b'`' => '◆',
        b'a' => '▒',
        b'b' => '␉',
        b'c' => '␌',
        b'd' => '␍',
        b'e' => '␊',
        b'f' => '°',
        b'g' => '±',
        b'h' => '␤',
        b'i' => '␋',
        b'j' => '┘',
        b'k' => '┐',
        b'l' => '┌',
        b'm' => '└',
        b'n' => '┼',
        b'o' => '⎺',
        b'p' => '⎻',
        b'q' => '─',
        b'r' => '⎼',
        b's' => '⎽',
        b't' => '├',
        b'u' => '┤',
        b'v' => '┴',
        b'w' => '┬',
        b'x' => '│',
        b'y' => '≤',
        b'z' => '≥',
        b'{' => 'π',
        b'|' => '≠',
        b'}' => '£',
        b'~' => '·',
        _ => byte as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::{Color, Rgb};

    #[test]
    fn dec_special_graphics_maps_g0_box_drawing_characters() {
        let mut term = Terminal::new(12, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b(0lqk\x1b(BZ");
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, '┌');
        assert_eq!(line[1].ch, '─');
        assert_eq!(line[2].ch, '┐');
        assert_eq!(line[3].ch, 'Z');
    }

    #[test]
    fn dec_special_graphics_g1_switches_with_so_and_si() {
        let mut term = Terminal::new(12, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b)0q\x0eq\x0fq");
        let line = term.line(0).unwrap();
        assert_eq!(line[0].ch, 'q');
        assert_eq!(line[1].ch, '─');
        assert_eq!(line[2].ch, 'q');
    }

    #[test]
    fn ris_resets_dec_character_set_designations() {
        let mut term = Terminal::new(12, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b(0\x1bcq");
        assert_eq!(term.line(0).unwrap()[0].ch, 'q');
    }

    #[test]
    fn parses_dec_mouse_tracking_and_sgr_modes() {
        let mut term = Terminal::new(80, 24);
        let mut parser = VtParser::new();
        // This is the combined sequence emitted by the terminfo XM capability.
        parser.advance(&mut term, b"\x1b[?1006;1000h");
        assert_eq!(term.mouse_tracking(), crate::terminal::MouseTracking::Normal);
        assert_eq!(term.report_mouse(0, 3, 4, false, false).unwrap(), b"\x1b[<0;4;5M".to_vec());
        parser.advance(&mut term, b"\x1b[?1006;1000l");
        assert_eq!(term.mouse_tracking(), crate::terminal::MouseTracking::Disabled);
        assert_eq!(term.report_mouse(0, 0, 0, false, false), None);
    }

    #[test]
    fn osc52_set_and_query_queue_clipboard_actions() {
        let mut term = Terminal::new(80, 24);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b]52;c;SGVsbG8=\x07\x1b]52;p;?\x1b\\");
        assert_eq!(
            term.take_clipboard_requests(),
            vec![
                crate::terminal::ClipboardRequest::Set {
                    selection: ClipboardSelection::Clipboard,
                    text: "Hello".to_owned(),
                },
                crate::terminal::ClipboardRequest::Get {
                    selection: ClipboardSelection::Primary,
                },
            ]
        );
    }

    #[test]
    fn osc52_rejects_malformed_or_unsupported_clipboard_payloads() {
        let mut term = Terminal::new(80, 24);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b]52;c;SGVsbG8\x07\x1b]52;c;@@==\x07\x1b]52;x;SGVsbG8=\x07");
        assert!(term.take_clipboard_requests().is_empty());
    }

    #[test]
    fn osc52_rejects_non_utf8_clipboard_text() {
        let mut term = Terminal::new(80, 24);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b]52;c;/w==\x07");
        assert!(term.take_clipboard_requests().is_empty());
    }

    #[test]
    fn base64_decoder_enforces_padding_and_output_limit() {
        assert_eq!(base64_decode(b"SGVsbG8=", 8).unwrap(), b"Hello");
        assert!(base64_decode(b"SGVsbG8", 8).is_none());
        assert!(base64_decode(b"SGVsbG9=", 8).is_none());
        assert!(base64_decode(b"SGVsbG8=", 4).is_none());
    }

    #[test]
    fn combining_scalar_survives_utf8_split_across_reads() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"e\xcc");
        parser.advance(&mut term, b"\x81");
        assert_eq!(term.selection_text(crate::terminal::Selection::new((0, 0), (0, 0))), "e\u{301}");
    }

    #[test]
    fn zwj_grapheme_sequence_survives_arbitrary_pty_chunk_boundaries() {
        let mut terminal = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        for chunk in "👨‍👩‍👧‍👦X".as_bytes().chunks(2) {
            parser.advance(&mut terminal, chunk);
        }
        let line = terminal.line(0).unwrap();
        assert_eq!(line[0].ch, '👨');
        assert_eq!(line[0].display_width(), 2);
        assert!(line[1].wide_dummy);
        assert_eq!(line[2].ch, 'X');
    }

    #[test]
    fn handles_utf8_split_across_reads() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, &[0xe7, 0x95]);
        parser.advance(&mut term, &[0x8c]);
        assert_eq!(term.line(0).unwrap()[0].ch, '界');
    }

    #[test]
    fn sgr_and_cursor_sequences_are_applied() {
        let mut term = Terminal::new(10, 3);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b[31;1mA\x1b[2;4HB");
        assert_eq!(term.line(0).unwrap()[0].style.fg, Color::Indexed(1));
        assert!(term.line(0).unwrap()[0].style.bold);
        assert_eq!(term.line(1).unwrap()[3].ch, 'B');
    }

    #[test]
    fn osc_title_is_bounded_and_control_free() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b]2;hello\x07");
        assert_eq!(term.title(), "hello");
    }

    #[test]
    fn malformed_sequences_do_not_panic_or_allocate_unboundedly() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        let mut bytes = vec![0x1b, b'['];
        bytes.extend(std::iter::repeat_n(b'9', 100_000));
        bytes.push(b'm');
        parser.advance(&mut term, &bytes);
        parser.advance(&mut term, b"ok");
        assert_eq!(term.line(0).unwrap()[0].ch, 'o');
    }

    #[test]
    fn oversized_osc_is_discarded_until_terminator() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        let mut bytes = b"\x1b]2;".to_vec();
        bytes.extend(std::iter::repeat_n(b'x', config::MAX_OSC_BYTES + 100));
        bytes.extend_from_slice(b"\x07ok");
        parser.advance(&mut term, &bytes);
        assert_eq!(term.title(), config::APP_NAME);
        assert_eq!(term.line(0).unwrap()[0].ch, 'o');
        assert_eq!(term.line(0).unwrap()[1].ch, 'k');
    }

    #[test]
    fn csi_numeric_parameters_saturate_at_the_configured_limit() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b[999999999999999999999999m");
        assert_eq!(parser.params, vec![Some(config::MAX_CSI_VALUE)]);
    }

    #[test]
    fn sgr_colon_form_supports_curly_dotted_and_dashed_underline() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b[4:3mA\x1b[4:4mB\x1b[4:5mC\x1b[4:0mD");

        assert_eq!(term.line(0).unwrap()[0].style.underline, crate::terminal::UnderlineStyle::Curly);
        assert_eq!(term.line(0).unwrap()[1].style.underline, crate::terminal::UnderlineStyle::Dotted);
        assert_eq!(term.line(0).unwrap()[2].style.underline, crate::terminal::UnderlineStyle::Dashed);
        assert_eq!(term.line(0).unwrap()[3].style.underline, crate::terminal::UnderlineStyle::None);
    }

    #[test]
    fn sgr_colon_form_supports_indexed_and_truecolor_channels() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(
            &mut term,
            b"\x1b[38:2::12:34:56;48:5:200;58:2:0:20:30:40mX",
        );
        let style = term.line(0).unwrap()[0].style;
        assert_eq!(style.fg, Color::Rgb(Rgb::new(12, 34, 56)));
        assert_eq!(style.bg, Color::Indexed(200));
        assert_eq!(style.underline_color, Some(Color::Rgb(Rgb::new(20, 30, 40))));
    }

    #[test]
    fn excessive_colon_subparameters_reject_only_the_malformed_csi() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b[4:1:2:3:4:5:6:7:8mA\x1b[4:3mB");
        assert_eq!(term.line(0).unwrap()[0].style.underline, crate::terminal::UnderlineStyle::None);
        assert_eq!(term.line(0).unwrap()[1].style.underline, crate::terminal::UnderlineStyle::Curly);
    }

    #[test]
    fn truecolor_csi_round_trip() {
        let mut term = Terminal::new(8, 2);
        let mut parser = VtParser::new();
        parser.advance(&mut term, b"\x1b[38;2;10;20;30mX");
        assert_eq!(term.line(0).unwrap()[0].style.fg, Color::Rgb(Rgb::new(10, 20, 30)));
    }

    #[test]
    fn escape_hts_and_csi_tbc_control_tab_stops() {
        let mut term = Terminal::new(20, 2);
        let mut parser = VtParser::new();

        term.move_cursor(0, 3);
        parser.advance(&mut term, b"\x1bH");
        term.move_cursor(0, 0);
        term.tab();
        assert_eq!(term.cursor(), (3, 0));

        parser.advance(&mut term, b"\x1b[3g");
        term.move_cursor(0, 0);
        term.tab();
        assert_eq!(term.cursor(), (19, 0));
    }
}
