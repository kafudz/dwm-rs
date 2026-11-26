//! Month-calendar popup opened by clicking the bar clock.
//!
//! Like the application menu, the popup is the same executable started as a
//! short-lived child (`dwm-rs --calendar --geometry x,y,w,h [--bottom]`), so a
//! slow or crashing popup can never stall or take down the window manager.
//! It is an override-redirect window that grabs the pointer: a click outside
//! it, or Escape, closes it.
//!
//! Keys: Left/PageUp and Right/PageDown change month, Up/Down change year,
//! Home or `t` jumps to today, Escape or `q` closes. The mouse wheel changes
//! month; the `<` and `>` header buttons do the same, and clicking the title
//! returns to today.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    GrabMode, InputFocus, PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::clock::date_output;
use crate::config::DEFAULT_CONFIG;
use crate::font::FontSet;
use crate::keys::KeyMap;
use crate::menu::{grab_keyboard, keymap, mix, parse_rect, round_corners};
use crate::util::Rect;

const CAL_WM_CLASS: &[u8] = b"dwm-rs-calendar\0dwm-rs-calendar\0";
const CAL_TITLE: &[u8] = b"dwm-rs calendar";

const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const ASCII_Q: u32 = 0x0071;
const ASCII_T: u32 = 0x0074;

/// Outer padding, and the gap between the popup and the bar.
const PAD: u32 = 14;
const EDGE_GAP: u32 = 4;
const CELL_W: u32 = 44;
const FONT_PX: f32 = 15.0;
/// A month never needs more than six week rows.
const WEEK_ROWS: u32 = 6;

/// Gap between the weather block and the calendar header.
const WEATHER_GAP: u32 = 10;
/// Width of the weather icon column.
const WEATHER_ICON_COL: u32 = 28;
/// Keep the condition text clear of the right-aligned temperature.
const WEATHER_TEXT_GAP: u32 = 12;
/// wttr.in one-line format: condition | temperature | location.
const WEATHER_URL: &str = "https://wttr.in/?format=%C%7C%t%7C%l";
/// Reuse a cached observation for this long before calling wttr.in again.
const WEATHER_TTL: Duration = Duration::from_secs(15 * 60);
/// Network timeout for the weather request, in seconds.
const WEATHER_TIMEOUT: &str = "3";

/// Gap between the calendar grid and the power section.
const POWER_GAP: u32 = 10;
/// Gap between the "Power" title and the button grid.
const POWER_TITLE_GAP: u32 = 4;
/// Gap between power buttons.
const BUTTON_GAP: u32 = 8;
/// Gap between a button's icon and its label.
const BUTTON_TEXT_GAP: u32 = 8;
const BUTTON_COLS: u32 = 2;
const BUTTON_ROWS: u32 = 2;
/// Tint used for a destructive action awaiting confirmation.
const DANGER: u32 = 0x00d0_5050;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
/// Weeks start on Monday.
const WEEKDAYS: [&str; 7] = ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"];

/// One-line weather observation shown above the calendar.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Weather {
    condition: String,
    temp: String,
    location: String,
}

impl Weather {
    fn unavailable() -> Self {
        Self {
            condition: "Weather unavailable".to_owned(),
            ..Self::default()
        }
    }

    /// Nerd Font glyph matching the condition text.
    fn icon(&self) -> &'static str {
        let c = self.condition.to_ascii_lowercase();
        if c.contains("thunder") || c.contains("storm") {
            "\u{f0595}"
        } else if c.contains("snow") || c.contains("sleet") || c.contains("ice") {
            "\u{f05a0}"
        } else if c.contains("rain") || c.contains("drizzle") || c.contains("shower") {
            "\u{f059f}"
        } else if c.contains("fog") || c.contains("mist") || c.contains("haze") {
            "\u{f0591}"
        } else if c.contains("wind") {
            "\u{f05a8}"
        } else if c.contains("partly") {
            "\u{f0599}"
        } else if c.contains("cloud") || c.contains("overcast") {
            "\u{f0590}"
        } else if c.contains("clear") || c.contains("sun") {
            "\u{f05a3}"
        } else {
            "\u{f0599}"
        }
    }

    /// Dim second line: the place name, or a neutral label when the service
    /// only returned coordinates.
    fn subtitle(&self) -> &str {
        if !self.location.is_empty() {
            &self.location
        } else if self.condition == "Weather unavailable" {
            ""
        } else {
            "Local conditions"
        }
    }
}

/// Trim control characters, collapse whitespace, and cap the length so a
/// surprise from the weather service cannot blow up the popup.
fn clean_weather_field(text: &str, max: usize) -> String {
    let cleaned = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    cleaned.chars().take(max).collect()
}

/// Parse wttr.in's `condition|temperature|location` line.
fn parse_weather(text: &str) -> Option<Weather> {
    let line = text.lines().find(|l| !l.trim().is_empty())?.trim();
    let mut parts = line.split('|').map(str::trim);
    let condition = clean_weather_field(parts.next().unwrap_or(""), 28);
    if condition.is_empty() {
        return None;
    }
    let temp = clean_weather_field(parts.next().unwrap_or(""), 10);
    let location = clean_weather_field(parts.next().unwrap_or(""), 24);
    // wttr.in sometimes answers with raw coordinates instead of a place name.
    let location = if is_coordinate_location(&location) {
        String::new()
    } else {
        location
    };
    Some(Weather {
        condition,
        temp,
        location,
    })
}

/// True when `location` is just a latitude/longitude pair, which reads badly in
/// the popup.
fn is_coordinate_location(location: &str) -> bool {
    !location.is_empty()
        && location.chars().any(|c| c.is_ascii_digit())
        && location
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | ',' | '.' | '-' | '+'))
}

fn weather_cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("dwm-rs").join("weather"))
}

fn fresh_cached_weather() -> Option<Weather> {
    let path = weather_cache_path()?;
    let age = fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
    if age > WEATHER_TTL {
        return None;
    }
    parse_weather(&fs::read_to_string(path).ok()?)
}

fn stale_cached_weather() -> Option<Weather> {
    let path = weather_cache_path()?;
    parse_weather(&fs::read_to_string(path).ok()?)
}

fn fetch_weather() -> Option<String> {
    let out = Command::new("curl")
        .args(["-fsS", "--max-time", WEATHER_TIMEOUT, WEATHER_URL])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?;
    parse_weather(&text)?;
    Some(text)
}

fn store_weather(text: &str) {
    let Some(path) = weather_cache_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, text);
}

/// Fresh cache, then wttr.in, then a stale cache, then a friendly fallback.
/// Blocking, but this runs in the short-lived popup child, never in the WM.
fn weather_now() -> Weather {
    if let Some(weather) = fresh_cached_weather() {
        return weather;
    }
    if let Some(text) = fetch_weather() {
        store_weather(&text);
        if let Some(weather) = parse_weather(&text) {
            return weather;
        }
    }
    stale_cached_weather().unwrap_or_else(Weather::unavailable)
}

/// Power/session actions shown at the bottom of the popup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Power {
    Lock,
    Logout,
    Reboot,
    Shutdown,
}

impl Power {
    /// Grid order: Lock / Log out on the first row, Reboot / Shut down below.
    const ALL: [Power; 4] = [Power::Lock, Power::Logout, Power::Reboot, Power::Shutdown];

    fn label(self) -> &'static str {
        match self {
            Power::Lock => "Lock",
            Power::Logout => "Log out",
            Power::Reboot => "Reboot",
            Power::Shutdown => "Shut down",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Power::Lock => "\u{f023}",
            Power::Logout => "\u{f08b}",
            Power::Reboot => "\u{f021}",
            Power::Shutdown => "\u{f0425}",
        }
    }

    /// Destructive actions need a second click to confirm.
    fn destructive(self) -> bool {
        !matches!(self, Power::Lock)
    }
}

/// Spawn the selected action. The popup closes immediately afterwards; the
/// child keeps running (i3lock, logind, systemd).
fn run_power(action: Power) {
    let mut cmd = match action {
        Power::Lock => Command::new("i3lock"),
        Power::Logout => {
            let mut cmd = Command::new("loginctl");
            match std::env::var("XDG_SESSION_ID") {
                Ok(id) if !id.is_empty() => {
                    cmd.args(["terminate-session", &id]);
                }
                _ => {
                    let user = std::env::var("USER").unwrap_or_default();
                    if user.is_empty() {
                        return;
                    }
                    cmd.args(["terminate-user", &user]);
                }
            }
            cmd
        }
        Power::Reboot => {
            let mut cmd = Command::new("systemctl");
            cmd.arg("reboot");
            cmd
        }
        Power::Shutdown => {
            let mut cmd = Command::new("systemctl");
            cmd.arg("poweroff");
            cmd
        }
    };
    let _ = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Parsed command line for the calendar child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarInvocation {
    pub geometry: Option<Rect>,
    /// Anchor to the bottom edge of the area (bar at the bottom of the screen).
    pub bottom: bool,
    /// Absolute x of the right edge of the bar item the popup belongs to
    /// (`--anchor-right N`). Used by the network popup and by the power button,
    /// which hangs the system popup below itself; the clock leaves it unset so
    /// the calendar stays centred.
    pub anchor_right: Option<i32>,
}

/// Parse `--calendar [--geometry x,y,w,h] [--bottom]`. `None` means the
/// arguments are not a calendar invocation.
pub fn parse_cli(args: &[String]) -> Option<Result<CalendarInvocation>> {
    if args.first().map(String::as_str) != Some("--calendar") {
        return None;
    }
    Some(parse_args(&args[1..]))
}

pub(crate) fn parse_args(rest: &[String]) -> Result<CalendarInvocation> {
    let mut geometry = None;
    let mut bottom = false;
    let mut anchor_right = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = rest[i].as_str();
        if arg == "--geometry" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--geometry needs x,y,width,height"))?;
            geometry = Some(parse_rect(value)?);
            i += 2;
        } else if let Some(value) = arg.strip_prefix("--geometry=") {
            geometry = Some(parse_rect(value)?);
            i += 1;
        } else if arg == "--anchor-right" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--anchor-right needs a pixel position"))?;
            anchor_right = Some(value.parse()?);
            i += 2;
        } else if arg == "--bottom" {
            bottom = true;
            i += 1;
        } else {
            return Err(anyhow!("unknown calendar argument: {arg}"));
        }
    }
    Ok(CalendarInvocation {
        geometry,
        bottom,
        anchor_right,
    })
}

// ------------------------------------------------------------- date maths

pub fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days in `month` (1-12). Out-of-range months yield 30 rather than panicking.
pub fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 30,
    }
}

/// Weekday of a date, `0` = Monday … `6` = Sunday (Sakamoto's method).
pub fn weekday_monday0(year: i32, month: u32, day: u32) -> u32 {
    const T: [i32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let m = month.clamp(1, 12);
    let y = if m < 3 { year - 1 } else { year };
    let sunday0 = (y + y / 4 - y / 100 + y / 400 + T[(m - 1) as usize] + day as i32).rem_euclid(7);
    ((sunday0 + 6) % 7) as u32
}

/// Convert days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
pub fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as i32;
    (year, month, day)
}

/// Parse `YYYY-MM-DD`, rejecting impossible dates.
pub fn parse_ymd(text: &str) -> Option<(i32, u32, u32)> {
    let mut parts = text.trim().split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) {
        return None;
    }
    (1..=days_in_month(year, month))
        .contains(&day)
        .then_some((year, month, day))
}

/// Today's local date. `date(1)` knows the time zone; if it is unavailable the
/// UTC date is used so the popup still opens.
fn today() -> (i32, u32, u32) {
    parse_ymd(&date_output("+%Y-%m-%d")).unwrap_or_else(|| {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        civil_from_days((secs / 86_400) as i64)
    })
}

/// The month being shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct View {
    year: i32,
    month: u32,
}

impl View {
    fn shift_months(&mut self, delta: i32) {
        let index = self
            .year
            .saturating_mul(12)
            .saturating_add(self.month as i32 - 1);
        let index = index.saturating_add(delta);
        self.year = index.div_euclid(12);
        self.month = index.rem_euclid(12) as u32 + 1;
    }
}

// --------------------------------------------------------------- geometry

struct Metrics {
    width: u32,
    height: u32,
    cell_h: u32,
    header_h: u32,
    weather_h: u32,
    /// Top of the calendar header, below the weather block.
    header_top: u32,
    /// Top of the power section, below the calendar grid.
    power_top: u32,
    power_title_h: u32,
    power_btn_h: u32,
}

impl Metrics {
    fn new(font: &FontSet) -> Self {
        let cell_h = font.height + 14;
        let header_h = font.height + 18;
        let weather_h = font.height * 2 + 12;
        let header_top = PAD + weather_h + WEATHER_GAP;
        let power_top = header_top + header_h + cell_h * (WEEK_ROWS + 1) + POWER_GAP;
        let power_title_h = font.height + 10;
        let power_btn_h = font.height + 14;
        let power_h = power_title_h
            + POWER_TITLE_GAP
            + power_btn_h * BUTTON_ROWS
            + BUTTON_GAP * (BUTTON_ROWS - 1);
        Self {
            width: PAD * 2 + CELL_W * 7,
            height: power_top + power_h + PAD,
            cell_h,
            header_h,
            weather_h,
            header_top,
            power_top,
            power_title_h,
            power_btn_h,
        }
    }

    /// `(x, y, width, height)` of power button `index` in the 2x2 grid.
    fn power_button_rect(&self, index: usize) -> (i32, i32, u32, u32) {
        let col = index as u32 % BUTTON_COLS;
        let row = index as u32 / BUTTON_COLS;
        let total_gap = BUTTON_GAP * (BUTTON_COLS - 1);
        let btn_w = (self.width.saturating_sub(PAD * 2 + total_gap)) / BUTTON_COLS;
        let x = PAD + col * (btn_w + BUTTON_GAP);
        let y = self.power_top
            + self.power_title_h
            + POWER_TITLE_GAP
            + row * (self.power_btn_h + BUTTON_GAP);
        (x as i32, y as i32, btn_w, self.power_btn_h)
    }
}

enum Hit {
    Prev,
    Next,
    Title,
    /// The weather block: no action.
    Weather,
    Power(Power),
    Outside,
}

/// Classify a click inside the popup. The header and the power buttons are
/// interactive; clicks elsewhere keep the existing "jump to today" behaviour.
fn hit_test(m: &Metrics, x: i32, y: i32) -> Hit {
    let inside = x >= 0 && y >= 0 && x < m.width as i32 && y < m.height as i32;
    if !inside {
        return Hit::Outside;
    }
    for (i, action) in Power::ALL.iter().enumerate() {
        let (bx, by, bw, bh) = m.power_button_rect(i);
        if x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32 {
            return Hit::Power(*action);
        }
    }
    let header_top = m.header_top as i32;
    if y < header_top {
        return Hit::Weather;
    }
    if y >= header_top + m.header_h as i32 {
        return Hit::Title;
    }
    if x < (PAD + CELL_W) as i32 {
        Hit::Prev
    } else if x >= (m.width - PAD - CELL_W) as i32 {
        Hit::Next
    } else {
        Hit::Title
    }
}

fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_right: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    let x = match anchor_right {
        // Hang below the bar item, right edges aligned.
        Some(right) => right.saturating_sub(m.width as i32),
        None => area
            .x
            .saturating_add((area.w.saturating_sub(m.width) / 2) as i32),
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + EDGE_GAP) as i32)
    } else {
        area.y.saturating_add(EDGE_GAP as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        x.clamp(0, max_x).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(0, max_y).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
    )
}

// ---------------------------------------------------------------- drawing

fn centered(
    font: &FontSet,
    pixels: &mut [u32],
    m: &Metrics,
    cx: i32,
    cw: u32,
    top: i32,
    h: u32,
    text: &str,
    fg: u32,
) {
    let tw = font.text_width(text);
    let x = cx + (cw.saturating_sub(tw) / 2) as i32;
    let y = top + (h.saturating_sub(font.height) / 2) as i32;
    font.draw_text_at(pixels, m.width, m.height, x, y, tw + 2, 0, text, fg);
}

fn draw(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    image: &mut Option<Image<'static>>,
    pixels: &mut Vec<u32>,
    font: &FontSet,
    m: &Metrics,
    view: View,
    today: (i32, u32, u32),
    weather: &Weather,
    pending: Option<Power>,
    root_depth: u8,
) -> Result<()> {
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let rule = mix(bg, colors.norm_fg, 0.18);
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let (w, h) = (m.width, m.height);

    pixels.clear();
    pixels.resize(w as usize * h as usize, bg);
    FontSet::fill_rect(pixels, w, h, 0, 0, w, 1, border);
    FontSet::fill_rect(pixels, w, h, 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(pixels, w, h, 0, 0, 1, h, border);
    FontSet::fill_rect(pixels, w, h, w as i32 - 1, 0, 1, h, border);

    // Weather block: condition icon, condition, right-aligned temperature, and
    // the location underneath.
    let weather_top = PAD as i32;
    let weather_text_x = (PAD + WEATHER_ICON_COL) as i32;
    let line1_y = weather_top + 2;
    let line2_y = line1_y + font.height as i32;
    let icon_y = weather_top + (m.weather_h.saturating_sub(font.height) / 2) as i32;
    font.draw_text_at(
        pixels,
        w,
        h,
        PAD as i32,
        icon_y,
        WEATHER_ICON_COL,
        0,
        weather.icon(),
        accent,
    );
    let temp_w = if weather.temp.is_empty() {
        0
    } else {
        font.text_width(&weather.temp) + WEATHER_TEXT_GAP
    };
    let condition_w = (w as i32 - PAD as i32 - weather_text_x - temp_w as i32).max(0) as u32;
    font.draw_text_at(
        pixels,
        w,
        h,
        weather_text_x,
        line1_y,
        condition_w,
        0,
        &weather.condition,
        colors.sel_fg,
    );
    if !weather.temp.is_empty() {
        let tw = font.text_width(&weather.temp);
        font.draw_text_at(
            pixels,
            w,
            h,
            (w - PAD) as i32 - tw as i32,
            line1_y,
            tw + 2,
            0,
            &weather.temp,
            colors.norm_fg,
        );
    }
    if !weather.subtitle().is_empty() {
        font.draw_text_at(
            pixels,
            w,
            h,
            weather_text_x,
            line2_y,
            ((w - PAD) as i32 - weather_text_x).max(0) as u32,
            0,
            weather.subtitle(),
            dim,
        );
    }
    let weather_sep = (PAD + m.weather_h + WEATHER_GAP / 2) as i32;
    FontSet::fill_rect(pixels, w, h, PAD as i32, weather_sep, w - 2 * PAD, 1, rule);

    // Header: previous, "Month Year", next.
    let top = m.header_top as i32;
    centered(
        font,
        pixels,
        m,
        PAD as i32,
        CELL_W,
        top,
        m.header_h,
        "<",
        colors.norm_fg,
    );
    centered(
        font,
        pixels,
        m,
        (w - PAD - CELL_W) as i32,
        CELL_W,
        top,
        m.header_h,
        ">",
        colors.norm_fg,
    );
    let title = format!(
        "{} {}",
        MONTHS[(view.month.clamp(1, 12) - 1) as usize],
        view.year
    );
    centered(
        font,
        pixels,
        m,
        (PAD + CELL_W) as i32,
        w - 2 * (PAD + CELL_W),
        top,
        m.header_h,
        &title,
        colors.sel_fg,
    );

    // Weekday labels.
    let row0 = top + m.header_h as i32;
    for (col, label) in WEEKDAYS.iter().enumerate() {
        let cx = (PAD + col as u32 * CELL_W) as i32;
        centered(font, pixels, m, cx, CELL_W, row0, m.cell_h, label, dim);
    }

    // Day grid.
    let first = weekday_monday0(view.year, view.month, 1);
    let days = days_in_month(view.year, view.month);
    let is_today_month = today.0 == view.year && today.1 == view.month;
    for day in 1..=days {
        let slot = first + day - 1;
        let (col, row) = (slot % 7, slot / 7);
        let cx = (PAD + col * CELL_W) as i32;
        let cy = row0 + ((row + 1) * m.cell_h) as i32;
        let is_today = is_today_month && day == today.2;
        let fg = if is_today {
            FontSet::fill_rect(
                pixels,
                w,
                h,
                cx + 2,
                cy + 1,
                CELL_W - 4,
                m.cell_h - 2,
                accent,
            );
            colors.sel_fg
        } else if col == 6 {
            // Sundays are slightly dimmed to mark the end of the week.
            mix(colors.norm_fg, bg, 0.25)
        } else {
            colors.norm_fg
        };
        centered(
            font,
            pixels,
            m,
            cx,
            CELL_W,
            cy,
            m.cell_h,
            &day.to_string(),
            fg,
        );
    }

    // Power section: a title and a 2x2 grid of session actions. Destructive
    // actions turn into "Confirm?" on the first click.
    let power_top = m.power_top as i32;
    FontSet::fill_rect(
        pixels,
        w,
        h,
        PAD as i32,
        power_top - (POWER_GAP as i32 / 2),
        w - 2 * PAD,
        1,
        rule,
    );
    centered(
        font,
        pixels,
        m,
        PAD as i32,
        w - 2 * PAD,
        power_top,
        m.power_title_h,
        "Power",
        colors.sel_fg,
    );
    for (i, action) in Power::ALL.iter().enumerate() {
        let (bx, by, bw, bh) = m.power_button_rect(i);
        let active = pending == Some(*action);
        let button_bg = if active {
            mix(bg, DANGER, 0.45)
        } else {
            action_bg
        };
        FontSet::fill_rect(pixels, w, h, bx, by, bw, bh, button_bg);
        round_corners(pixels, w, h, bx, by, bw, bh, bg);
        let fg = if active { 0x00ff_ffff } else { colors.sel_fg };
        let label = if active { "Confirm?" } else { action.label() };
        let icon = action.icon();
        let icon_w = font.text_width(icon);
        let label_w = font.text_width(label);
        let total = icon_w + BUTTON_TEXT_GAP + label_w;
        let start = bx + (bw.saturating_sub(total) / 2) as i32;
        let ty = by + (bh.saturating_sub(font.height) / 2) as i32;
        font.draw_text_at(pixels, w, h, start, ty, icon_w + 2, 0, icon, fg);
        font.draw_text_at(
            pixels,
            w,
            h,
            start + icon_w as i32 + BUTTON_TEXT_GAP as i32,
            ty,
            label_w + 2,
            0,
            label,
            fg,
        );
    }

    let needs_buffer = image
        .as_ref()
        .is_none_or(|img| img.width() != w as u16 || img.height() != h as u16);
    if needs_buffer {
        *image = Some(Image::allocate_native(
            w as u16,
            h as u16,
            root_depth,
            conn.setup(),
        )?);
    }
    let image = image.as_mut().expect("image buffer was just allocated");
    write_pixels(image, pixels.as_slice());
    image.put(conn, window, gc, 0, 0)?;
    Ok(())
}

// ------------------------------------------------------------- event loop

fn calendar_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    map: &KeyMap,
    m: &Metrics,
    weather: &Weather,
    root_depth: u8,
) -> Result<()> {
    let today = today();
    let home = View {
        year: today.0,
        month: today.1,
    };
    let mut view = home;
    let mut pixels = Vec::new();
    let mut image = None;
    let mut pending: Option<Power> = None;

    loop {
        draw(
            conn,
            gc,
            window,
            &mut image,
            &mut pixels,
            font,
            m,
            view,
            today,
            weather,
            pending,
            root_depth,
        )?;
        conn.flush()?;

        match conn.wait_for_event()? {
            Event::KeyPress(e) => {
                pending = None;
                let sym = map.lookup(e.detail, 0).unwrap_or(0);
                match sym {
                    XK_ESCAPE | ASCII_Q => break,
                    XK_LEFT | XK_PAGE_UP => view.shift_months(-1),
                    XK_RIGHT | XK_PAGE_DOWN => view.shift_months(1),
                    XK_UP => view.shift_months(-12),
                    XK_DOWN => view.shift_months(12),
                    XK_HOME | ASCII_T => view = home,
                    _ => {}
                }
            }
            Event::ButtonPress(e) => {
                // The pointer grab reports clicks anywhere on screen relative
                // to the grab window, so `Outside` covers the whole desktop.
                let hit = if e.event == window {
                    hit_test(m, i32::from(e.event_x), i32::from(e.event_y))
                } else {
                    Hit::Outside
                };
                match (e.detail, hit) {
                    (_, Hit::Outside) => break,
                    (1, Hit::Power(action)) => {
                        if !action.destructive() || pending == Some(action) {
                            run_power(action);
                            break;
                        }
                        pending = Some(action);
                    }
                    (_, Hit::Power(_)) => {}
                    (1, Hit::Prev) | (4, _) => {
                        pending = None;
                        view.shift_months(-1);
                    }
                    (1, Hit::Next) | (5, _) => {
                        pending = None;
                        view.shift_months(1);
                    }
                    (1, Hit::Title) => {
                        pending = None;
                        view = home;
                    }
                    _ => pending = None,
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub fn run(invocation: CalendarInvocation) -> Result<()> {
    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn
        .setup()
        .roots
        .get(screen_num)
        .cloned()
        .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let area = invocation
        .geometry
        .unwrap_or_else(|| Rect::new(0, 0, screen_w, screen_h));

    // Fetch weather before creating the window: the popup is a short-lived
    // child, so blocking here never stalls the WM. The cache makes repeat
    // opens instant.
    let weather = weather_now();
    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX))?;
    let m = Metrics::new(&font);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_right,
        &m,
        screen_w,
        screen_h,
    );

    let previous_focus = conn.get_input_focus()?.reply()?;
    let gc = conn.generate_id()?;
    conn.create_gc(gc, screen.root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        m.width.min(u32::from(u16::MAX)) as u16,
        m.height.min(u32::from(u16::MAX)) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            // Override-redirect: the WM never manages or tiles the popup.
            .override_redirect(1)
            .event_mask(EventMask::EXPOSURE | EventMask::KEY_PRESS | EventMask::BUTTON_PRESS),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        CAL_WM_CLASS.len() as u32,
        CAL_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        CAL_TITLE.len() as u32,
        CAL_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;

    if !grab_keyboard(&conn, window) {
        eprintln!("dwm-rs calendar: could not grab the keyboard; keys may not reach the popup");
    }
    conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)?;
    conn.grab_pointer(
        true,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        GrabMode::ASYNC,
        GrabMode::ASYNC,
        x11rb::NONE,
        x11rb::NONE,
        x11rb::CURRENT_TIME,
    )
    .ok();
    conn.flush()?;

    let result = calendar_loop(
        &conn,
        gc,
        window,
        &font,
        &keymap(&conn)?,
        &m,
        &weather,
        screen.root_depth,
    );

    conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
    conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
    conn.set_input_focus(
        previous_focus.revert_to,
        previous_focus.focus,
        x11rb::CURRENT_TIME,
    )
    .ok();
    conn.flush().ok();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leap_years_and_month_lengths() {
        assert!(is_leap(2024) && is_leap(2000));
        assert!(!is_leap(1900) && !is_leap(2026));
        assert_eq!(days_in_month(2024, 2), 29);
        assert_eq!(days_in_month(2026, 2), 28);
        assert_eq!(days_in_month(2026, 11), 30);
        assert_eq!(days_in_month(2026, 12), 31);
    }

    #[test]
    fn weekday_is_monday_based() {
        assert_eq!(weekday_monday0(2026, 11, 26), 3); // Thursday
        assert_eq!(weekday_monday0(2026, 11, 1), 6); // Sunday
        assert_eq!(weekday_monday0(2026, 2, 1), 6); // Sunday
        assert_eq!(weekday_monday0(2000, 1, 1), 5); // Saturday
        assert_eq!(weekday_monday0(1970, 1, 1), 3); // Thursday
    }

    #[test]
    fn civil_dates_from_epoch_days() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_783), (2026, 11, 26));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_from_days(19_782), (2024, 2, 29));
    }

    #[test]
    fn parses_dates_and_rejects_nonsense() {
        assert_eq!(parse_ymd("2026-11-26\n"), Some((2026, 11, 26)));
        assert_eq!(parse_ymd("2026-02-29"), None);
        assert_eq!(parse_ymd("2026-13-01"), None);
        assert_eq!(parse_ymd("2026-11"), None);
        assert_eq!(parse_ymd("2026-11-01-02"), None);
        assert_eq!(parse_ymd(""), None);
    }

    #[test]
    fn month_navigation_wraps_years() {
        let mut v = View {
            year: 2026,
            month: 12,
        };
        v.shift_months(1);
        assert_eq!(
            v,
            View {
                year: 2027,
                month: 1
            }
        );
        v.shift_months(-1);
        assert_eq!(
            v,
            View {
                year: 2026,
                month: 12
            }
        );
        let mut v = View {
            year: 2026,
            month: 1,
        };
        v.shift_months(-1);
        assert_eq!(
            v,
            View {
                year: 2025,
                month: 12
            }
        );
        v.shift_months(-12);
        assert_eq!(
            v,
            View {
                year: 2024,
                month: 12
            }
        );
    }

    #[test]
    fn every_month_fits_six_rows() {
        for year in [2023, 2024, 2026, 2100] {
            for month in 1..=12 {
                let slots = weekday_monday0(year, month, 1) + days_in_month(year, month);
                assert!(slots <= WEEK_ROWS * 7, "{year}-{month}");
            }
        }
    }

    #[test]
    fn parses_cli() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(parse_cli(&args(&["--menu", "apps"])).is_none());
        let inv = parse_cli(&args(&[
            "--calendar",
            "--geometry",
            "0,30,1920,1050",
            "--bottom",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(inv.geometry, Some(Rect::new(0, 30, 1920, 1050)));
        assert!(inv.bottom);
        assert!(parse_cli(&args(&["--calendar", "--bogus"]))
            .unwrap()
            .is_err());
    }

    fn test_metrics() -> Metrics {
        Metrics {
            width: 336,
            height: 446,
            cell_h: 30,
            header_h: 34,
            weather_h: 50,
            header_top: 74,
            power_top: 328,
            power_title_h: 28,
            power_btn_h: 32,
        }
    }

    #[test]
    fn popup_is_centred_and_kept_on_screen() {
        let m = test_metrics();
        let area = Rect::new(0, 30, 1920, 1050);
        let (x, y) = popup_origin(area, false, None, &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), ((1920 - 336) / 2, 34));
        let (_, y) = popup_origin(area, true, None, &m, 1920, 1080);
        assert_eq!(i32::from(y), 30 + 1050 - 450);
        let tiny = Rect::new(0, 0, 100, 100);
        let (x, y) = popup_origin(tiny, false, None, &m, 100, 100);
        assert_eq!((x, y), (0, 0));
        // The power button anchors the popup under itself.
        let (x, y) = popup_origin(area, false, Some(1900), &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), (1900 - 336, 34));
    }

    #[test]
    fn header_hit_zones() {
        let m = test_metrics();
        assert!(matches!(hit_test(&m, 20, 80), Hit::Prev));
        assert!(matches!(hit_test(&m, 320, 80), Hit::Next));
        assert!(matches!(hit_test(&m, 168, 80), Hit::Title));
        assert!(matches!(hit_test(&m, 20, 20), Hit::Weather));
        assert!(matches!(hit_test(&m, -1, 20), Hit::Outside));
        assert!(matches!(hit_test(&m, 336, 20), Hit::Outside));
    }

    #[test]
    fn power_buttons_are_hit_tested_in_the_grid() {
        let m = test_metrics();
        // First button: Lock. Last button: Shut down.
        assert!(matches!(hit_test(&m, 20, 370), Hit::Power(Power::Lock)));
        assert!(matches!(
            hit_test(&m, 180, 410),
            Hit::Power(Power::Shutdown)
        ));
    }

    #[test]
    fn parses_weather_line() {
        let w = parse_weather("Light rain|+26°C|Tangerang, Banten, ID\n").expect("weather");
        assert_eq!(w.condition, "Light rain");
        assert_eq!(w.temp, "+26°C");
        assert_eq!(w.location, "Tangerang, Banten, ID");
        assert_eq!(w.icon(), "\u{f059f}");
        assert!(parse_weather("").is_none());
        assert!(parse_weather("   \n").is_none());
    }

    #[test]
    fn weather_icons_follow_the_condition() {
        let icon = |condition: &str| {
            Weather {
                condition: condition.to_owned(),
                ..Weather::default()
            }
            .icon()
        };
        assert_eq!(icon("Sunny"), "\u{f05a3}");
        assert_eq!(icon("Clear"), "\u{f05a3}");
        assert_eq!(icon("Partly cloudy"), "\u{f0599}");
        assert_eq!(icon("Overcast"), "\u{f0590}");
        assert_eq!(icon("Light rain"), "\u{f059f}");
        assert_eq!(icon("Thunderstorm"), "\u{f0595}");
        assert_eq!(icon("Snow"), "\u{f05a0}");
        assert_eq!(icon("Fog"), "\u{f0591}");
        assert_eq!(icon("Windy"), "\u{f05a8}");
    }

    #[test]
    fn weather_fields_are_cleaned_and_capped() {
        assert_eq!(clean_weather_field("  Light\nrain  ", 20), "Light rain");
        assert_eq!(clean_weather_field("abcdef", 3), "abc");
    }

    #[test]
    fn coordinate_locations_are_hidden() {
        assert!(is_coordinate_location("-6.175000, 106.828600"));
        assert!(is_coordinate_location("51.5,-0.12"));
        assert!(!is_coordinate_location("Tangerang, Banten, ID"));
        assert!(!is_coordinate_location(""));
        let w = parse_weather("Light rain|+28°C|-6.175000,106.828600").expect("weather");
        assert!(w.location.is_empty());
        assert_eq!(w.subtitle(), "Local conditions");
    }

    #[test]
    fn weather_subtitle_prefers_the_place_name() {
        let w = Weather {
            location: "Bangkok".to_owned(),
            ..Weather::default()
        };
        assert_eq!(w.subtitle(), "Bangkok");
        assert_eq!(Weather::unavailable().subtitle(), "");
    }

    #[test]
    fn power_actions_have_distinct_labels_and_icons() {
        let mut labels = Vec::new();
        for action in Power::ALL {
            assert!(!labels.contains(&action.label()));
            labels.push(action.label());
            assert_eq!(action.icon().chars().count(), 1);
        }
        assert!(!Power::Lock.destructive());
        assert!(Power::Logout.destructive());
        assert!(Power::Reboot.destructive());
        assert!(Power::Shutdown.destructive());
    }
}
