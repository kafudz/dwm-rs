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
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    AtomEnum, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    PropMode, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::clock::date_output;
use crate::config::DEFAULT_CONFIG;
use crate::font::{FontSet, POPUP_ICON_SIZE};
use crate::keys::KeyMap;
use crate::menu::{
    exit_when_orphaned, keymap, mix, parse_rect, relay_click_to_wm, PopupSession, WorkspaceWatch,
};
use crate::network::output_with_timeout;
use crate::present;
use crate::util::{wait_for_x_input, Rect};

/// How often an in-flight weather fetch is checked while the calendar idles.
const WEATHER_POLL_INTERVAL: Duration = Duration::from_millis(100);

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
/// wttr.in returns one short line; reject unexpectedly large responses/cache files.
const MAX_WEATHER_BYTES: usize = 4 * 1024;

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

fn read_weather_cache(path: &std::path::Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take((MAX_WEATHER_BYTES + 1) as u64)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= MAX_WEATHER_BYTES).then_some(text)
}

fn fresh_cached_weather() -> Option<Weather> {
    let path = weather_cache_path()?;
    let age = fs::metadata(&path).ok()?.modified().ok()?.elapsed().ok()?;
    if age > WEATHER_TTL {
        return None;
    }
    parse_weather(&read_weather_cache(&path)?)
}

fn stale_cached_weather() -> Option<Weather> {
    let path = weather_cache_path()?;
    parse_weather(&read_weather_cache(&path)?)
}

fn fetch_weather() -> Option<String> {
    // The shared process helper enforces a wall-clock timeout and a finite
    // stdout ceiling. `--max-filesize` additionally asks curl to reject large
    // responses before downloading them when the server provides a size.
    let out = output_with_timeout(
        Command::new(DEFAULT_CONFIG.curl_cmd).args([
            "-fsS",
            "--max-time",
            WEATHER_TIMEOUT,
            "--max-filesize",
            "4096",
            WEATHER_URL,
        ]),
        Duration::from_secs(4),
    )
    .ok()?;
    if !out.status.success() || out.stdout.len() > MAX_WEATHER_BYTES {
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
    // Write a sibling file and rename it into place, so a reader (or a crash
    // mid-write) never sees a truncated cache entry.
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, text).is_ok() && fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

/// Weather lookups contact wttr.in, so they are off unless enabled in
/// config (`weather_enabled`) or via the `DWM_RS_WEATHER` environment
/// switch. When disabled there is no cache read and no network activity.
fn weather_enabled() -> bool {
    match std::env::var("DWM_RS_WEATHER") {
        Ok(value) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => DEFAULT_CONFIG.weather_enabled,
    }
}

/// Return cached weather immediately and refresh stale/missing data in the
/// background. The calendar window must not wait on DNS or wttr.in before it
/// becomes visible; the result is sent back to the event loop when ready.
fn initial_weather() -> (Weather, Receiver<Weather>) {
    let (tx, rx) = mpsc::channel();
    if !weather_enabled() {
        drop(tx);
        return (Weather::unavailable(), rx);
    }
    if let Some(weather) = fresh_cached_weather() {
        drop(tx);
        return (weather, rx);
    }

    let fallback = stale_cached_weather().unwrap_or_else(Weather::unavailable);
    let _ = thread::Builder::new()
        .name("dwm-rs-weather".into())
        .spawn(move || {
            if let Some(text) = fetch_weather() {
                if let Some(weather) = parse_weather(&text) {
                    store_weather(&text);
                    let _ = tx.send(weather);
                }
            }
        });
    (fallback, rx)
}

/// Parsed command line for the calendar child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarInvocation {
    pub geometry: Option<Rect>,
    /// Anchor to the bottom edge of the area (bar at the bottom of the screen).
    pub bottom: bool,
    /// Absolute x of the right edge of the bar item the popup belongs to
    /// (`--anchor-right N`). Right-aligns the popup under that item; the clock
    /// leaves it unset so the calendar stays centred.
    pub anchor_right: Option<i32>,
    /// Absolute x of the centre of the bar control that opened the popup
    /// (`--anchor-center N`). Used by status popups and the dynamically placed
    /// clock calendar; the popup is centred under that point and kept on screen.
    pub anchor_center: Option<i32>,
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
    let mut anchor_center = None;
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
        } else if arg == "--anchor-center" {
            let value = rest
                .get(i + 1)
                .ok_or_else(|| anyhow!("--anchor-center needs a pixel position"))?;
            anchor_center = Some(value.parse()?);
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
        anchor_center,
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
}

impl Metrics {
    fn new(font: &FontSet) -> Self {
        let cell_h = font.height + 14;
        let header_h = font.height + 18;
        let weather_h = font.height * 2 + 12;
        let header_top = PAD + weather_h + WEATHER_GAP;
        Self {
            width: PAD * 2 + CELL_W * 7,
            height: header_top + header_h + cell_h * (WEEK_ROWS + 1) + PAD,
            cell_h,
            header_h,
            weather_h,
            header_top,
        }
    }
}

enum Hit {
    Prev,
    Next,
    Title,
    /// The weather block: no action.
    Weather,
    Outside,
}

/// Classify a click inside the popup. The calendar header is interactive;
/// clicks elsewhere keep the existing "jump to today" behaviour.
fn hit_test(m: &Metrics, x: i32, y: i32) -> Hit {
    let inside = x >= 0 && y >= 0 && x < m.width as i32 && y < m.height as i32;
    if !inside {
        return Hit::Outside;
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
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    // Prefer the centre of the clicked control. This matters when the clock is
    // dynamically shifted away from the monitor midpoint to make room for the
    // right-side status controls. Keep the older right-edge anchor as a
    // compatibility fallback for callers that still use it.
    let x = if let Some(centre) = anchor_center {
        centre.saturating_sub((m.width / 2) as i32)
    } else if let Some(right) = anchor_right {
        right.saturating_sub(m.width as i32)
    } else {
        area.x
            .saturating_add((area.w.saturating_sub(m.width) / 2) as i32)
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
    root_depth: u8,
) -> Result<()> {
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let rule = mix(bg, colors.norm_fg, 0.18);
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
    let icon_y = weather_top + (m.weather_h.saturating_sub(POPUP_ICON_SIZE) / 2) as i32;
    font.draw_icon_fitted(
        pixels,
        w,
        h,
        PAD as i32,
        icon_y,
        POPUP_ICON_SIZE,
        POPUP_ICON_SIZE,
        weather.icon().chars().next().unwrap_or(' '),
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
    let Some(image) = image.as_mut() else {
        return Err(anyhow!("image buffer is unavailable"));
    };
    write_pixels(image, pixels.as_slice());
    present::put_image(conn, window, gc, root_depth, image)?;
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
    mut weather: Weather,
    weather_rx: Receiver<Weather>,
    root_depth: u8,
    mut watch: Option<WorkspaceWatch>,
) -> Result<()> {
    let today = today();
    let home = View {
        year: today.0,
        month: today.1,
    };
    let mut view = home;
    let mut pixels = Vec::new();
    let mut image = None;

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
            &weather,
            root_depth,
        )?;
        conn.flush()?;

        // Poll X11 events while a weather refresh is in flight. The timed
        // receive keeps input latency bounded without busy-spinning. Once the
        // channel closes, return to a normal blocking X11 wait.
        let event = loop {
            if let Some(event) = conn.poll_for_event()? {
                break Some(event);
            }
            match weather_rx.try_recv() {
                Ok(updated) => {
                    weather = updated;
                    break None;
                }
                Err(TryRecvError::Disconnected) => break Some(conn.wait_for_event()?),
                Err(TryRecvError::Empty) => {}
            }
            // Sleep in the kernel until input arrives or the weather check
            // is due again (10 Hz at most, instead of a 50 Hz spin).
            wait_for_x_input(conn, WEATHER_POLL_INTERVAL)?;
        };
        let Some(event) = event else {
            continue;
        };
        if watch
            .as_mut()
            .is_some_and(|watch| watch.changed(conn, &event))
        {
            break;
        }
        match event {
            Event::KeyPress(e) => {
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
                    (_, Hit::Outside) => {
                        relay_click_to_wm(conn, window, &e);
                        break;
                    }
                    (1, Hit::Prev) | (4, _) => view.shift_months(-1),
                    (1, Hit::Next) | (5, _) => view.shift_months(1),
                    (1, Hit::Title) => view = home,
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => break,
            Event::DestroyNotify(e) if e.window == window => break,
            _ => {}
        }
    }
    Ok(())
}

pub fn run(invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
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

    // Cached weather is shown immediately. A refresh runs in the background
    // and updates the popup when it completes, so the clock never feels dead
    // while the network is unavailable or wttr.in is slow.
    let (weather, weather_rx) = initial_weather();
    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(FONT_PX))?;
    let m = Metrics::new(&font);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_right,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );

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
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            ),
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

    let map = keymap(&conn)?;
    let watch = WorkspaceWatch::new(&conn, screen.root);
    let result = {
        let _session = PopupSession::acquire(
            &conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        )?;
        calendar_loop(
            &conn,
            gc,
            window,
            &font,
            &map,
            &m,
            weather,
            weather_rx,
            screen.root_depth,
            watch,
        )
    };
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
        assert_eq!(inv.anchor_center, None);
        let inv = parse_cli(&args(&["--calendar", "--anchor-center", "960"]))
            .unwrap()
            .unwrap();
        assert_eq!(inv.anchor_center, Some(960));
        assert!(parse_cli(&args(&["--calendar", "--anchor-center"]))
            .unwrap()
            .is_err());
        assert!(parse_cli(&args(&["--calendar", "--bogus"]))
            .unwrap()
            .is_err());
    }

    fn test_metrics() -> Metrics {
        Metrics {
            width: 336,
            height: 356,
            cell_h: 30,
            header_h: 34,
            weather_h: 50,
            header_top: 74,
        }
    }

    #[test]
    fn popup_is_centred_and_kept_on_screen() {
        let m = test_metrics();
        let area = Rect::new(0, 30, 1920, 1050);
        let (x, y) = popup_origin(area, false, None, None, &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), ((1920 - 336) / 2, 34));
        let (_, y) = popup_origin(area, true, None, None, &m, 1920, 1080);
        assert_eq!(i32::from(y), 30 + 1050 - 360);
        let tiny = Rect::new(0, 0, 100, 100);
        let (x, y) = popup_origin(tiny, false, None, None, &m, 100, 100);
        assert_eq!((x, y), (0, 0));
        // An explicit anchor aligns the popup under the invoking bar item.
        let (x, y) = popup_origin(area, false, Some(1900), None, &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), (1900 - 336, 34));

        // Dynamic clock placement may move left of the monitor midpoint. The
        // calendar must follow the actual clock anchor, not recenter itself.
        let (x, y) = popup_origin(area, false, None, Some(430), &m, 1920, 1080);
        assert_eq!((i32::from(x), i32::from(y)), (430 - 168, 34));

        // Keep the anchored popup fully inside the screen near either edge.
        let (left_x, _) = popup_origin(area, false, None, Some(20), &m, 1920, 1080);
        let (right_x, _) = popup_origin(area, false, None, Some(1910), &m, 1920, 1080);
        assert_eq!(left_x, 0);
        assert_eq!(right_x, 1584);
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
}
