//! Popup UI for the network/volume/battery/bluetooth popups: panel
//! rendering, hit-testing and the modal event loops. Split from
//! `network.rs`; the data layer (nmcli/pactl/sysfs parsing) stays there.

use super::*;

fn push_volume(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.vol {
        lines.push(line_detail(
            Kind::VolumeHeader,
            volume_icon(v),
            "Volume",
            volume_detail(v),
        ));
        lines.push(line(Kind::VolumeSlider, "", ""));
    }
}

fn push_microphone(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(v) = panel.mic {
        lines.push(line_detail(
            Kind::MicrophoneHeader,
            microphone_icon(v),
            "Microphone",
            microphone_detail(v),
        ));
        lines.push(line(Kind::MicrophoneSlider, "", ""));
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Output {
    id: String,
    label: String,
    headphones: bool,
    active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SinkPort {
    name: String,
    description: String,
    available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SinkInfo {
    name: String,
    description: String,
    ports: Vec<SinkPort>,
    active_port: Option<String>,
}

fn parse_sinks(text: &str) -> Vec<SinkInfo> {
    let mut sinks: Vec<SinkInfo> = Vec::new();
    let mut in_ports = false;
    for raw in text.lines() {
        let l = raw.trim();
        if l.starts_with("Sink #") {
            sinks.push(SinkInfo::default());
            in_ports = false;
            continue;
        }
        let Some(sink) = sinks.last_mut() else {
            continue;
        };
        if let Some(v) = l.strip_prefix("Name: ") {
            sink.name = v.trim().to_owned();
        } else if let Some(v) = l.strip_prefix("Description: ") {
            sink.description = v.trim().to_owned();
        } else if l == "Ports:" {
            in_ports = true;
        } else if let Some(v) = l.strip_prefix("Active Port: ") {
            sink.active_port = Some(v.trim().to_owned());
            in_ports = false;
        } else if in_ports {
            if let Some((name, rest)) = l.split_once(": ") {
                let description = rest.split(" (type:").next().unwrap_or(rest).trim();
                sink.ports.push(SinkPort {
                    name: name.trim().to_owned(),
                    description: description.to_owned(),
                    available: !rest.contains("not available"),
                });
            } else {
                in_ports = false;
            }
        }
    }
    sinks.retain(|s| !s.name.is_empty());
    sinks
}

fn compact_words(text: &str, max_words: usize, max_chars: usize) -> String {
    let short: String = text
        .split_whitespace()
        .take(max_words)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(max_chars)
        .collect();
    let mut chars = short.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => short,
    }
}

fn compact_output_label(name: &str, description: &str) -> String {
    let description = description
        .trim()
        .trim_start_matches("[Out] ")
        .trim_start_matches("[In] ");
    if !description.is_empty() && description.chars().count() <= 16 {
        return description.to_owned();
    }
    let stem = name.strip_suffix("__sink").unwrap_or(name);
    let raw = stem
        .rsplit_once("__")
        .map_or(stem, |(_, value)| value)
        .rsplit('.')
        .next()
        .unwrap_or(stem)
        .replace(['_', '-'], " ");
    let mut words: Vec<&str> = raw.split_whitespace().collect();
    if words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("analog"))
    {
        words.remove(0);
    }
    let label = compact_words(&words.join(" "), 2, 14);
    if label.is_empty() || label.chars().all(|c| c.is_ascii_digit()) {
        let fallback = compact_words(description, 2, 14);
        if !fallback.is_empty() {
            return fallback;
        }
    }
    if label.is_empty() {
        "Output".to_owned()
    } else {
        label
    }
}

fn looks_like_headphones(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "headphone",
        "headset",
        "earphone",
        "earbud",
        "bluez",
        "a2dp",
    ]
    .iter()
    .any(|k| t.contains(k))
}

fn build_outputs(sinks: &[SinkInfo], default_sink: &str) -> Vec<Output> {
    if let Some(sink) = sinks.iter().find(|s| s.name == default_sink) {
        let usable: Vec<&SinkPort> = sink
            .ports
            .iter()
            .filter(|p| p.available || sink.active_port.as_deref() == Some(p.name.as_str()))
            .collect();
        if usable.len() >= 2 {
            return usable
                .into_iter()
                .map(|p| Output {
                    id: format!("port:{}\t{}", sink.name, p.name),
                    label: compact_output_label(&p.name, &p.description),
                    headphones: looks_like_headphones(&format!("{} {}", p.name, p.description)),
                    active: sink.active_port.as_deref() == Some(p.name.as_str()),
                })
                .collect();
        }
    }
    sinks
        .iter()
        .map(|s| Output {
            id: format!("sink:{}", s.name),
            label: compact_output_label(&s.name, &s.description),
            headphones: looks_like_headphones(&format!("{} {}", s.name, s.description)),
            active: s.name == default_sink,
        })
        .collect()
}

fn read_outputs() -> Vec<Output> {
    let Some(text) = pactl(&["list", "sinks"]) else {
        return Vec::new();
    };
    let default_sink = pactl(&["get-default-sink"]).unwrap_or_default();
    build_outputs(&parse_sinks(&text), default_sink.trim())
}

fn push_outputs(lines: &mut Vec<Line>, outputs: &[Output]) {
    if outputs.is_empty() {
        return;
    }
    let headphones_active = outputs.iter().any(|o| o.active && o.headphones);
    lines.push(line_detail(
        Kind::OutputHeader,
        if headphones_active {
            ICON_HEADPHONES
        } else {
            ICON_SPEAKER
        },
        "Output",
        if headphones_active { "Headphones" } else { "" },
    ));
    for o in outputs {
        let (kind, icon) = (
            if o.active {
                Kind::OutputActive
            } else {
                Kind::Output
            },
            if o.headphones {
                ICON_HEADPHONES
            } else {
                ICON_SPEAKER
            },
        );
        let mut l = line(kind, icon, o.label.clone());
        l.id = o.id.clone();
        lines.push(l);
    }
}

fn run_set_output(id: &str) -> Result<()> {
    if let Some(rest) = id.strip_prefix("port:") {
        let (sink, port) = rest
            .split_once('\t')
            .ok_or_else(|| anyhow!("malformed output id"))?;
        return checked_command(DEFAULT_CONFIG.pactl_cmd, &["set-sink-port", sink, port]);
    }
    let sink = id
        .strip_prefix("sink:")
        .ok_or_else(|| anyhow!("malformed output id"))?;
    checked_command(DEFAULT_CONFIG.pactl_cmd, &["set-default-sink", sink])?;
    if let Some(list) = pactl(&["list", "short", "sink-inputs"]) {
        for input in list.lines().filter_map(|l| l.split_whitespace().next()) {
            let _ = checked_command(DEFAULT_CONFIG.pactl_cmd, &["move-sink-input", input, sink]);
        }
    }
    Ok(())
}

fn push_brightness(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(p) = panel.bright {
        lines.push(line_detail(
            Kind::BrightnessHeader,
            ICON_BRIGHT,
            "Brightness",
            brightness_detail(p),
        ));
        lines.push(line(Kind::BrightnessSlider, "", ""));
    }
}

fn push_battery(lines: &mut Vec<Line>, panel: Panel) {
    if let Some(b) = panel.battery {
        lines.push(line_detail(
            Kind::BatteryHeader,
            battery_icon(b),
            "Battery",
            battery_detail(b),
        ));
        lines.push(line(Kind::BatteryBar, "", ""));
        lines.push(line(Kind::BatteryEstimate, "", battery_estimate(b)));
        lines.push(line(Kind::BatteryInfo, "", battery_size_text(b)));
        lines.push(line(Kind::BatteryInfo, "", battery_health_text(b)));
    }
}

fn push_power(lines: &mut Vec<Line>) {
    lines.push(line(Kind::PowerHeader, ICON_POWER, "Power"));
    lines.push(line(Kind::PowerButtons, "", ""));
}

fn push_network(
    lines: &mut Vec<Line>,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
) {
    lines.push(line(Kind::Header, ICON_GLOBE, "Network"));
    match devices {
        None => lines.push(line(
            Kind::Dim,
            "",
            "nmcli (NetworkManager) is not available",
        )),
        Some(devices) => {
            let mut any = false;
            for d in devices {
                let connected = d.state.starts_with("connected");
                if !connected && !d.state.starts_with("connecting") {
                    continue;
                }
                let named = !d.connection.is_empty() && d.connection != "--";
                let what = if connected && named {
                    d.connection.clone()
                } else {
                    short_state(&d.state).to_owned()
                };
                lines.push(line(
                    Kind::Normal,
                    "",
                    format!("{} \u{b7} {}", d.name, what),
                ));
                any = true;
            }
            if !any {
                lines.push(line(Kind::Dim, "", "Not connected"));
            }
        }
    }

    let (wifi_icon, wifi_detail) = match panel.wifi_enabled {
        Some(true) => (
            ICON_WIFI,
            format!(
                "On \u{b7} {} {} \u{b7} click to disable",
                aps.len(),
                if aps.len() == 1 {
                    "network"
                } else {
                    "networks"
                }
            ),
        ),
        Some(false) => (ICON_OFFLINE, "Off \u{b7} click to enable".to_owned()),
        None => (ICON_WIFI, format!("{} networks", aps.len())),
    };
    lines.push(line_detail(
        Kind::WifiHeader,
        wifi_icon,
        "Wi-Fi",
        wifi_detail,
    ));
    if panel.wifi_enabled == Some(false) {
        lines.push(line(Kind::Dim, "", "Wi-Fi is disabled"));
    } else if aps.is_empty() {
        let message = if devices.is_some() {
            "No Wi-Fi networks found"
        } else {
            "Wi-Fi scan unavailable"
        };
        lines.push(line(Kind::Dim, "", message));
    } else {
        for ap in aps {
            let open = ap.security.is_empty() || ap.security == "--";
            let (kind, icon, action) = if ap.in_use {
                (Kind::Active, ICON_CHECK, "Disconnect")
            } else if open {
                (Kind::WifiAccessPoint, ICON_UNLOCK, "Connect")
            } else {
                (Kind::WifiAccessPoint, ICON_LOCK, "Connect")
            };
            lines.push(line_detail(
                kind,
                icon,
                ap.ssid.clone(),
                format!("{action} \u{b7} {}%", ap.signal),
            ));
        }
    }

    lines.push(line(Kind::Header, ICON_COG, "Options"));
    lines.push(line(Kind::Action, "", "Edit connections"));
}

fn build_popup(
    mode: PopupMode,
    devices: Option<&[Device]>,
    aps: &[AccessPoint],
    panel: Panel,
    outputs: &[Output],
    bluetooth: Option<&BtState>,
    pending: Option<&PendingOp>,
) -> Vec<Line> {
    let mut lines = Vec::new();
    match mode {
        PopupMode::Network => {
            push_network(&mut lines, devices, aps, panel);
            // Bluetooth sits below Wi-Fi and the connection options.
            lines.extend(build_bluetooth_lines(bluetooth, pending));
        }
        PopupMode::Volume => {
            push_volume(&mut lines, panel);
            push_microphone(&mut lines, panel);
            push_outputs(&mut lines, outputs);
            if lines.is_empty() {
                lines.push(line(Kind::Dim, "", "Volume control unavailable (pactl)"));
            }
        }
        PopupMode::System => {
            push_brightness(&mut lines, panel);
            let before_battery = lines.len();
            push_battery(&mut lines, panel);
            if lines.len() == before_battery {
                lines.push(line(Kind::Dim, "", "No battery found"));
            }
            push_power(&mut lines);
        }
    }
    lines
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusIcon {
    Network,
    Volume,
    Battery,
    Bluetooth,
}

/// Accent labels that communicate network state without changing the label's
/// click target or measured geometry.
pub fn status_label_foreground(label: &str, default: u32) -> u32 {
    match label {
        "OFF" => 0xff5f5f,
        "WAIT" => 0xffd75f,
        "MUTE" => 0x808080,
        _ => default,
    }
}

/// Map each textual status control to the same logical popup it opened when
/// represented by an icon. `BT` is retained for compatibility with the
/// keyboard-launched Bluetooth popup, although Bluetooth is not shown in the bar.
pub fn status_label_kind(label: &str) -> Option<StatusIcon> {
    match label {
        "NET" | "WIFI" | "LAN" | "WAIT" | "OFF" => Some(StatusIcon::Network),
        "VOL" | "MUTE" => Some(StatusIcon::Volume),
        "PWR" => Some(StatusIcon::Battery),
        "BT" => Some(StatusIcon::Bluetooth),
        _ => None,
    }
}

struct Metrics {
    width: u32,
    height: u32,
    rows: Vec<RowSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowSpan {
    top: u32,
    height: u32,
}

fn is_section_start(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Header
            | Kind::WifiHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::BrightnessHeader
            | Kind::OutputHeader
            | Kind::BluetoothHeader
            | Kind::PowerHeader
    )
}

fn is_track(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider | Kind::BatteryBar
    )
}

fn track_center(kind: Kind, row_mid: i32) -> i32 {
    if matches!(
        kind,
        Kind::VolumeSlider | Kind::MicrophoneSlider | Kind::BrightnessSlider
    ) {
        row_mid.saturating_sub(SLIDER_VERTICAL_OFFSET)
    } else {
        row_mid
    }
}

impl Metrics {
    fn new(font: &FontSet, lines: &[Line], available_width: u32) -> Self {
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let section_gap = ui_px(SECTION_GAP);
        let track_extra = ui_px(TRACK_ROW_EXTRA);
        let action_extra = ui_px(ACTION_ROW_EXTRA);
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
        let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

        let base = font.height + row_pad * 2;
        let mut rows = Vec::with_capacity(lines.len());
        let mut y = pad_y;
        for (i, l) in lines.iter().enumerate() {
            if i > 0 && is_section_start(l.kind) {
                y = y.saturating_add(section_gap);
            }
            let height = if is_track(l.kind) {
                base.saturating_add(track_extra)
            } else if matches!(l.kind, Kind::Action | Kind::BluetoothScan) {
                base.saturating_add(action_extra)
            } else if l.kind == Kind::PowerButtons {
                (font.height + pbtn_h_extra) * POWER_BUTTON_ROWS
                    + pbtn_gap * (POWER_BUTTON_ROWS - 1)
                    + pbtn_v_inset * 2
            } else {
                base
            };
            rows.push(RowSpan { top: y, height });
            y = y.saturating_add(height);
        }
        let height = if rows.is_empty() {
            pad_y * 2
        } else {
            y + pad_y
        };
        let min_w = ui_px(MIN_WIDTH);
        let max_w = ui_px(MAX_WIDTH).max(min_w);
        let width = Self::content_width(font, lines)
            .clamp(min_w, max_w)
            .min(available_width.max(1));
        Self {
            width,
            height,
            rows,
        }
    }

    fn content_width(font: &FontSet, lines: &[Line]) -> u32 {
        let pad = ui_px(PAD);
        let track_inset = ui_px(TRACK_INSET);
        let icon_col = ui_px(ICON_COL);
        let detail_gap = ui_px(DETAIL_GAP);
        let track_min_w = ui_px(TRACK_MIN_WIDTH);

        let row_width = lines.iter().fold(0u32, |widest, l| {
            let text_x = if matches!(l.kind, Kind::BatteryEstimate | Kind::BatteryInfo) {
                pad.saturating_add(track_inset)
            } else if l.icon.is_empty() {
                pad
            } else {
                pad.saturating_add(icon_col)
            };
            let detail = reserved_detail(l);
            let detail_width = if detail.is_empty() {
                0
            } else {
                font.text_width(detail).saturating_add(detail_gap)
            };
            let required = text_x
                .saturating_add(font.text_width(reserved_text(l)))
                .saturating_add(detail_width)
                .saturating_add(pad);
            widest.max(required)
        });
        if !lines.iter().any(|l| l.kind == Kind::PowerButtons) {
            return row_width.max(track_min_w);
        }
        let pbtn_gap = ui_px(POWER_BUTTON_GAP);
        let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);
        let pbtn_h_inset = ui_px(POWER_BUTTON_HORIZONTAL_INSET);
        let power_label = Power::ALL.iter().fold(0u32, |widest, action| {
            let width = font
                .text_width(action.icon())
                .saturating_add(pbtn_text_gap)
                .saturating_add(font.text_width(action.label()));
            widest.max(width)
        });
        let button_grid = power_label
            .saturating_add(pbtn_h_inset.saturating_mul(2))
            .saturating_mul(POWER_BUTTON_COLS)
            .saturating_add(pbtn_gap * (POWER_BUTTON_COLS - 1))
            .saturating_add(pad * 2);
        row_width.max(button_grid).max(track_min_w)
    }

    fn row_at(&self, y: i32) -> Option<usize> {
        let pad_y = ui_px(PAD_Y);
        if y < pad_y as i32 {
            return None;
        }
        let y = y as u32;
        self.rows
            .iter()
            .position(|r| y >= r.top && y < r.top.saturating_add(r.height))
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }
}

fn track_bounds(m: &Metrics) -> (i32, i32) {
    let pad = ui_px(PAD);
    let track_inset = ui_px(TRACK_INSET);
    (
        (pad + track_inset) as i32,
        (m.width - pad - track_inset) as i32,
    )
}

fn current_percent(panel: &Panel, target: Target) -> Option<u32> {
    match target {
        Target::Volume => panel.vol.map(|v| v.percent),
        Target::Microphone => panel.mic.map(|v| v.percent),
        Target::Brightness => panel.bright,
    }
}

fn apply_target(panel: &mut Panel, target: Target, percent: u32) {
    match target {
        Target::Volume => {
            if let Some(v) = panel.vol.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_volume(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_volume() {
                        *v = actual;
                    }
                }
            }
        }
        Target::Microphone => {
            if let Some(v) = panel.mic.as_mut() {
                let percent = percent.min(100);
                if v.percent != percent {
                    if set_microphone(percent) {
                        v.percent = percent;
                    } else if let Some(actual) = read_microphone() {
                        *v = actual;
                    }
                }
            }
        }
        Target::Brightness => {
            if let Some(b) = panel.bright.as_mut() {
                let percent = percent.clamp(5, 100);
                if *b != percent {
                    if set_brightness(percent) {
                        *b = percent;
                    } else if let Some(actual) = read_brightness() {
                        *b = actual;
                    }
                }
            }
        }
    }
}

fn popup_origin(
    area: Rect,
    bottom: bool,
    anchor_center: Option<i32>,
    m: &Metrics,
    screen_w: u32,
    screen_h: u32,
) -> (i16, i16) {
    let edge_gap = ui_px(EDGE_GAP);
    let x = match anchor_center {
        Some(centre) => centre.saturating_sub((m.width / 2) as i32),
        None => area.x.saturating_add(edge_gap as i32),
    };
    let y = if bottom {
        area.y
            .saturating_add(area.h as i32)
            .saturating_sub((m.height + edge_gap) as i32)
    } else {
        area.y.saturating_add(edge_gap as i32)
    };
    let max_x = screen_w.saturating_sub(m.width) as i32;
    let max_y = screen_h.saturating_sub(m.height) as i32;
    (
        x.clamp(0, max_x).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(0, max_y).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_track(
    pixels: &mut [u32],
    w: u32,
    h: u32,
    (x0, x1): (i32, i32),
    mid: i32,
    percent: u32,
    fill: u32,
    empty: u32,
    knob: Option<u32>,
) {
    let len = (x1 - x0).max(1);
    let thickness = ui_px(TRACK_THICKNESS);
    let track_top = mid.saturating_sub((thickness / 2) as i32);
    FontSet::fill_rect(pixels, w, h, x0, track_top, len as u32, thickness, empty);
    let end = x0 + (i64::from(len) * i64::from(percent.min(100)) / 100) as i32;
    let filled = (end - x0).max(0) as u32;
    if filled > 0 {
        FontSet::fill_rect(pixels, w, h, x0, track_top, filled, thickness, fill);
    }
    if let Some(color) = knob {
        let handle_h = ui_px(SLIDER_HANDLE_HEIGHT);
        let handle_top = mid.saturating_sub((handle_h / 2) as i32);
        FontSet::fill_rect(
            pixels,
            w,
            h,
            end,
            handle_top,
            SLIDER_HANDLE_WIDTH,
            handle_h,
            color,
        );
    }
}

fn power_button_rect(
    m: &Metrics,
    row_index: usize,
    index: usize,
    font_height: u32,
) -> Option<(i32, i32, u32, u32)> {
    let pad = ui_px(PAD);
    let pbtn_gap = ui_px(POWER_BUTTON_GAP);
    let pbtn_v_inset = ui_px(POWER_BUTTON_VERTICAL_INSET);
    let pbtn_h_extra = ui_px(POWER_BUTTON_HEIGHT_EXTRA);

    let row = *m.rows.get(row_index)?;
    let col = index as u32 % POWER_BUTTON_COLS;
    let button_row = index as u32 / POWER_BUTTON_COLS;
    let gap = pbtn_gap * (POWER_BUTTON_COLS - 1);
    let button_w = m.width.saturating_sub(pad * 2 + gap) / POWER_BUTTON_COLS;
    let button_h = font_height + pbtn_h_extra;
    let x = pad + col * (button_w + pbtn_gap);
    let y = row.top + pbtn_v_inset + button_row * (button_h + pbtn_gap);
    Some((x as i32, y as i32, button_w, button_h))
}

fn power_action_at(
    m: &Metrics,
    row_index: usize,
    x: i32,
    y: i32,
    font_height: u32,
) -> Option<Power> {
    Power::ALL.iter().enumerate().find_map(|(i, action)| {
        let (bx, by, bw, bh) = power_button_rect(m, row_index, i, font_height)?;
        (x >= bx && x < bx + bw as i32 && y >= by && y < by + bh as i32).then_some(*action)
    })
}

/// A rounded box with an outline: `edge` colour `thickness` pixels wide around
/// a `face` fill. `outside` is the colour behind the box, which shows through
/// the cut corners.
#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_bordered_box(
    pixels: &mut [u32],
    w: u32,
    h: u32,
    (x, y, bw, bh): (i32, i32, u32, u32),
    thickness: u32,
    face: u32,
    edge: u32,
    outside: u32,
) {
    FontSet::fill_rect(pixels, w, h, x, y, bw, bh, edge);
    let t = thickness.min(bw / 2).min(bh / 2);
    if bw > 2 * t && bh > 2 * t {
        let (ix, iy) = (x + t as i32, y + t as i32);
        let (iw, ih) = (bw - 2 * t, bh - 2 * t);
        FontSet::fill_rect(pixels, w, h, ix, iy, iw, ih, face);
        // The inner corners fade into the outline instead of the background.
        round_corners(pixels, w, h, ix, iy, iw, ih, edge);
    }
    round_corners(pixels, w, h, x, y, bw, bh, outside);
}

#[allow(clippy::too_many_arguments)]
fn draw(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    m: &Metrics,
    lines: &[Line],
    panel: Panel,
    pending_power: Option<Power>,
    root_depth: u8,
) -> Result<()> {
    let pad = ui_px(PAD);
    let section_gap = ui_px(SECTION_GAP);
    let icon_col = ui_px(ICON_COL);
    let detail_gap = ui_px(DETAIL_GAP);
    let switch_w = ui_px(SWITCH_W);
    let switch_h = ui_px(SWITCH_H);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);
    let pbtn_text_gap = ui_px(POWER_BUTTON_TEXT_GAP);

    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let rule = mix(bg, colors.norm_fg, 0.18);
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let empty = mix(bg, colors.norm_fg, 0.22);
    let bright_fill = mix(accent, colors.sel_fg, 0.5);
    // Outline of the buttons and switches, so they read as controls.
    let control_edge = mix(bg, colors.norm_fg, 0.4);
    let edge_px = ui_px(1).max(1);
    let (w, h) = (m.width, m.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, 1, h, border);
    FontSet::fill_rect(&mut pixels, w, h, w as i32 - 1, 0, 1, h, border);

    let text_x = (pad + icon_col) as i32;
    let right_edge = (w - pad) as i32;
    let bounds = track_bounds(m);
    for (i, l) in lines.iter().enumerate() {
        let Some(row) = m.rows.get(i) else {
            continue;
        };
        let top = row.top as i32;
        let row_h = row.height;
        let mid = top + row_h as i32 / 2;
        let fg = match l.kind {
            Kind::Header
            | Kind::WifiHeader
            | Kind::PowerHeader
            | Kind::VolumeHeader
            | Kind::MicrophoneHeader
            | Kind::BatteryHeader
            | Kind::BrightnessHeader
            | Kind::OutputHeader
            | Kind::OutputActive
            | Kind::BluetoothHeader
            | Kind::BtDeviceActive
            | Kind::Active => colors.sel_fg,
            Kind::BtDeviceLowBattery => 0xff5f5f,
            Kind::Dim | Kind::BatteryEstimate | Kind::BatteryInfo => dim,
            Kind::Action | Kind::BluetoothScan => colors.sel_fg,
            _ => colors.norm_fg,
        };
        if i > 0 && is_section_start(l.kind) {
            let sep_y = top - (section_gap as i32 / 2);
            FontSet::fill_rect(&mut pixels, w, h, pad as i32, sep_y, w - 2 * pad, 1, rule);
        }

        let track = match l.kind {
            Kind::VolumeSlider => {
                let v = panel.vol.unwrap_or(Volume {
                    percent: 0,
                    muted: false,
                });
                let fill = if v.muted { dim } else { bright_fill };
                Some((v.percent, fill, true))
            }
            Kind::MicrophoneSlider => {
                let v = panel.mic.unwrap_or(Volume {
                    percent: 0,
                    muted: false,
                });
                let fill = if v.muted { dim } else { bright_fill };
                Some((v.percent, fill, true))
            }
            Kind::BrightnessSlider => Some((panel.bright.unwrap_or(0), bright_fill, true)),
            Kind::BatteryBar => {
                let b = panel.battery.unwrap_or(Battery {
                    percent: 0,
                    charging: false,
                    state: "",
                    time_to_empty: None,
                    time_to_full: None,
                    full_uwh: None,
                    design_uwh: None,
                    cycles: None,
                });
                let fill = if b.charging {
                    0x0050_b070
                } else if b.percent <= 15 {
                    0x00d0_5050
                } else {
                    bright_fill
                };
                Some((b.percent, fill, false))
            }
            _ => None,
        };
        if let Some((percent, fill, knob)) = track {
            let knob = knob.then_some(colors.sel_fg);
            let track_mid = track_center(l.kind, mid);
            draw_track(
                &mut pixels,
                w,
                h,
                bounds,
                track_mid,
                percent,
                fill,
                empty,
                knob,
            );
            continue;
        }

        if l.kind == Kind::PowerButtons {
            for (button_index, action) in Power::ALL.iter().enumerate() {
                let Some((bx, by, bw, bh)) = power_button_rect(m, i, button_index, font.height)
                else {
                    continue;
                };
                let active = pending_power == Some(*action);
                let button_bg = if active {
                    mix(bg, DANGER, 0.45)
                } else {
                    action_bg
                };
                let button_edge = if active { DANGER } else { control_edge };
                draw_bordered_box(
                    &mut pixels,
                    w,
                    h,
                    (bx, by, bw, bh),
                    edge_px,
                    button_bg,
                    button_edge,
                    bg,
                );
                let fg = if active { 0x00ff_ffff } else { colors.sel_fg };
                let label = if active { "Confirm?" } else { action.label() };
                let icon_w = font.text_width(action.icon());
                let label_w = font.text_width(label);
                let total = icon_w + pbtn_text_gap + label_w;
                let start = bx + (bw.saturating_sub(total) / 2) as i32;
                let ty = by + (bh.saturating_sub(font.height) / 2) as i32;
                font.draw_text_at(
                    &mut pixels,
                    w,
                    h,
                    start,
                    ty,
                    icon_w + 2,
                    0,
                    action.icon(),
                    fg,
                );
                font.draw_text_at(
                    &mut pixels,
                    w,
                    h,
                    start + icon_w as i32 + pbtn_text_gap as i32,
                    ty,
                    label_w + 2,
                    0,
                    label,
                    fg,
                );
            }
            continue;
        }

        if matches!(
            l.kind,
            Kind::Active | Kind::OutputActive | Kind::BtDeviceActive
        ) {
            let row_w = w - 2 * (pad / 2);
            let rh = row_h.saturating_sub(2);
            let rx = (pad / 2) as i32;
            FontSet::fill_rect(&mut pixels, w, h, rx, top, row_w, rh, accent);
            round_corners(&mut pixels, w, h, rx, top, row_w, rh, bg);
        } else if matches!(
            l.kind,
            Kind::Action
                | Kind::BluetoothScan
                | Kind::WifiAccessPoint
                | Kind::Output
                | Kind::BtDevice
                | Kind::BtDeviceLowBattery
        ) {
            let row_w = w - 2 * (pad / 2);
            let rh = row_h.saturating_sub(6);
            let rx = (pad / 2) as i32;
            let ry = top + 3;
            FontSet::fill_rect(&mut pixels, w, h, rx, ry, row_w, rh, action_bg);
            round_corners(&mut pixels, w, h, rx, ry, row_w, rh, bg);
        }
        let y = top + (row_h.saturating_sub(font.height) / 2) as i32 - 1;
        let icon = live_icon(l, &panel);
        if let Some(glyph) = icon.chars().next() {
            let icon_y = top + (row_h.saturating_sub(popup_icon_sz) / 2) as i32;
            font.draw_icon_fitted(
                &mut pixels,
                w,
                h,
                pad as i32,
                icon_y,
                popup_icon_sz,
                popup_icon_sz,
                glyph,
                fg,
            );
        }
        let x = if matches!(l.kind, Kind::BatteryEstimate | Kind::BatteryInfo) {
            bounds.0
        } else if icon.is_empty() {
            pad as i32
        } else {
            text_x
        };
        let text = live_text(l, &panel);
        let is_switch = l.kind == Kind::BluetoothHeader
            || (l.kind == Kind::WifiHeader && panel.wifi_enabled.is_some());
        let detail = if is_switch {
            Cow::Borrowed("")
        } else {
            live_detail(l, &panel)
        };
        let detail_w = if detail.is_empty() {
            0
        } else {
            font.text_width(&detail) + detail_gap
        };
        if is_switch {
            let on = if l.kind == Kind::WifiHeader {
                panel.wifi_enabled == Some(true)
            } else {
                l.detail == "On"
            };
            let (sx, sy) = (
                right_edge - switch_w as i32,
                top + (row_h.saturating_sub(switch_h) / 2) as i32,
            );
            let track = if on {
                accent
            } else {
                mix(bg, colors.norm_fg, 0.3)
            };
            let switch_edge = if on { bright_fill } else { control_edge };
            draw_bordered_box(
                &mut pixels,
                w,
                h,
                (sx, sy, switch_w, switch_h),
                edge_px,
                track,
                switch_edge,
                bg,
            );
            let inset = ui_px(3).max(1);
            let knob = switch_h.saturating_sub(inset * 2).max(1);
            let kx = if on {
                sx + (switch_w - knob - inset) as i32
            } else {
                sx + inset as i32
            };
            FontSet::fill_rect(
                &mut pixels,
                w,
                h,
                kx,
                sy + inset as i32,
                knob,
                knob,
                colors.sel_fg,
            );
        }
        let reserved = if is_switch { switch_w + detail_gap } else { 0 };
        let text_w = (right_edge - x - reserved as i32).max(0) as u32;
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            x,
            y,
            text_w.saturating_sub(detail_w),
            0,
            &text,
            fg,
        );
        if !detail.is_empty() {
            let dw = font.text_width(&detail);
            let detail_fg = if matches!(
                l.kind,
                Kind::Active | Kind::OutputActive | Kind::BtDeviceActive
            ) {
                mix(accent, colors.sel_fg, 0.75)
            } else {
                dim
            };
            font.draw_text_at(
                &mut pixels,
                w,
                h,
                right_edge - dw as i32,
                y,
                dw,
                0,
                &detail,
                detail_fg,
            );
        }
    }

    let mut image = Image::allocate_native(w as u16, h as u16, root_depth, conn.setup())?;
    write_pixels(&mut image, &pixels);
    present::put_image(conn, window, gc, root_depth, &image)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn popup_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    map: &KeyMap,
    m: &Metrics,
    mode: PopupMode,
    lines: &[Line],
    access_points: &[AccessPoint],
    devices: Option<&[Device]>,
    panel: &mut Panel,
    root_depth: u8,
    mut watch: Option<WorkspaceWatch>,
    refresh_check: Option<&dyn Fn() -> bool>,
) -> Result<Option<PopupAction>> {
    let (tx0, tx1) = track_bounds(m);
    let icon_edge = (ui_px(PAD) + ui_px(ICON_COL)) as i32;
    let mut dragging: Option<Target> = None;
    let mut pending_power: Option<Power> = None;
    let mut last_battery_poll = Instant::now();
    let mut last_bt_poll = Instant::now();
    loop {
        draw(
            conn,
            gc,
            window,
            font,
            m,
            lines,
            *panel,
            pending_power,
            root_depth,
        )?;
        conn.flush()?;
        let event = if refresh_check.is_some() {
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                let due = BT_POLL_INTERVAL.saturating_sub(last_bt_poll.elapsed());
                if due.is_zero() {
                    last_bt_poll = Instant::now();
                    if refresh_check.is_some_and(|changed| changed()) {
                        return Ok(Some(PopupAction::Refresh));
                    }
                    continue;
                }
                wait_for_x_input(conn, due)?;
            }
        } else if mode == PopupMode::System {
            loop {
                if let Some(event) = conn.poll_for_event()? {
                    break Some(event);
                }
                let due = BATTERY_POLL_INTERVAL.saturating_sub(last_battery_poll.elapsed());
                if due.is_zero() {
                    if let Some(battery) = read_battery() {
                        panel.battery = Some(battery);
                    }
                    last_battery_poll = Instant::now();
                    break None;
                }
                wait_for_x_input(conn, due)?;
            }
        } else {
            Some(conn.wait_for_event()?)
        };
        let Some(event) = event else {
            continue;
        };
        if watch
            .as_mut()
            .is_some_and(|watch| watch.changed(conn, &event))
        {
            return Ok(None);
        }
        match event {
            Event::MotionNotify(e) => {
                if let Some(target) = dragging {
                    apply_target(
                        panel,
                        target,
                        slider_percent(i32::from(e.event_x), tx0, tx1),
                    );
                }
            }
            Event::ButtonRelease(_) => dragging = None,
            Event::KeyPress(e) => {
                if matches!(map.lookup(e.detail, 0), Some(XK_ESCAPE | ASCII_Q)) {
                    return Ok(None);
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !m.contains(x, y) {
                    relay_click_to_wm(conn, window, &e);
                    return Ok(None);
                }
                let row_index = m.row_at(y).filter(|&row| row < lines.len());
                let kind = row_index.and_then(|row| lines.get(row)).map(|l| l.kind);
                match e.detail {
                    1 => match kind {
                        Some(Kind::BluetoothScan) => return Ok(Some(PopupAction::BluetoothScan)),
                        Some(Kind::Action) => return Ok(Some(PopupAction::EditConnections)),
                        Some(Kind::WifiHeader) => {
                            if let Some(enabled) = panel.wifi_enabled {
                                return Ok(Some(PopupAction::ToggleWifi(!enabled)));
                            }
                        }
                        Some(Kind::WifiAccessPoint | Kind::Active) => {
                            if let Some(action) = row_index
                                .and_then(|row| lines.get(row))
                                .and_then(|line| wifi_action_for_row(line, access_points, devices))
                            {
                                return Ok(Some(action));
                            }
                        }
                        Some(Kind::BluetoothHeader) => {
                            let on = row_index
                                .and_then(|row| lines.get(row))
                                .is_some_and(|line| line.detail == "On");
                            return Ok(Some(PopupAction::BluetoothToggle(!on)));
                        }
                        Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothDevice(line.id.clone())));
                            }
                        }
                        Some(Kind::Output) => {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::SetOutput(line.id.clone())));
                            }
                        }
                        Some(Kind::PowerButtons) => {
                            if let Some(action) =
                                row_index.and_then(|row| power_action_at(m, row, x, y, font.height))
                            {
                                if !action.destructive() || pending_power == Some(action) {
                                    return Ok(Some(PopupAction::Power(action)));
                                }
                                pending_power = Some(action);
                            } else {
                                pending_power = None;
                            }
                        }
                        Some(Kind::VolumeHeader) if x < icon_edge => {
                            pending_power = None;
                            if let Some(v) = panel.vol.as_mut() {
                                if toggle_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_volume() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(Kind::MicrophoneHeader) if x < icon_edge => {
                            pending_power = None;
                            if let Some(v) = panel.mic.as_mut() {
                                if toggle_microphone_mute() {
                                    v.muted = !v.muted;
                                } else if let Some(actual) = read_microphone() {
                                    *v = actual;
                                }
                            }
                        }
                        Some(
                            k @ (Kind::VolumeSlider
                            | Kind::MicrophoneSlider
                            | Kind::BrightnessSlider),
                        ) => {
                            pending_power = None;
                            if let Some(target) = slider_target(k) {
                                dragging = Some(target);
                                apply_target(panel, target, slider_percent(x, tx0, tx1));
                            }
                        }
                        _ => pending_power = None,
                    },
                    3 => {
                        pending_power = None;
                        if matches!(
                            kind,
                            Some(Kind::BtDevice | Kind::BtDeviceActive | Kind::BtDeviceLowBattery)
                        ) {
                            if let Some(line) = row_index.and_then(|row| lines.get(row)) {
                                return Ok(Some(PopupAction::BluetoothForget(line.id.clone())));
                            }
                        }
                    }
                    4 | 5 => {
                        pending_power = None;
                        if let Some(target) = kind.and_then(slider_target) {
                            if let Some(now) = current_percent(panel, target) {
                                let delta = if e.detail == 4 {
                                    WHEEL_STEP
                                } else {
                                    -WHEEL_STEP
                                };
                                let next = (now as i32 + delta).clamp(0, 100) as u32;
                                apply_target(panel, target, next);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PromptLayout {
    width: u32,
    height: u32,
    row_h: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptHit {
    Connect,
    Cancel,
    Nothing,
}

impl PromptLayout {
    fn new(font_height: u32, available_width: u32) -> Self {
        let pad_y = ui_px(PAD_Y);
        let row_pad = ui_px(ROW_VERTICAL_PADDING);
        let prompt_gap = ui_px(PROMPT_GAP);
        let prompt_w = ui_px(PROMPT_WIDTH);
        let prompt_min_w = ui_px(PROMPT_MIN_WIDTH);
        let row_h = font_height + 2 * row_pad;
        Self {
            width: prompt_w.min(available_width).max(prompt_min_w),
            height: 2 * pad_y + 4 * row_h + 3 * prompt_gap,
            row_h,
        }
    }

    fn row_top(&self, index: u32) -> i32 {
        (ui_px(PAD_Y) + index * (self.row_h + ui_px(PROMPT_GAP))) as i32
    }

    fn buttons(&self) -> [(i32, u32); 2] {
        let pad = ui_px(PAD);
        let prompt_gap = ui_px(PROMPT_GAP);
        let inner = self.width.saturating_sub(2 * pad);
        let bw = inner.saturating_sub(prompt_gap) / 2;
        [(pad as i32, bw), ((pad + bw + prompt_gap) as i32, bw)]
    }

    fn contains(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.width as i32 && y < self.height as i32
    }

    fn hit(&self, x: i32, y: i32) -> PromptHit {
        let top = self.row_top(3);
        if y < top || y >= top + self.row_h as i32 {
            return PromptHit::Nothing;
        }
        let [(cx, cw), (px, pw)] = self.buttons();
        if x >= cx && x < cx + cw as i32 {
            PromptHit::Connect
        } else if x >= px && x < px + pw as i32 {
            PromptHit::Cancel
        } else {
            PromptHit::Nothing
        }
    }
}

fn masked(text: &str, capacity: usize) -> String {
    "\u{2022}".repeat(text.chars().count().min(capacity))
}

#[allow(clippy::too_many_arguments)]
fn draw_prompt(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    layout: &PromptLayout,
    ssid: &str,
    text: &str,
    root_depth: u8,
) -> Result<()> {
    let pad = ui_px(PAD);
    let icon_col = ui_px(ICON_COL);
    let field_pad = ui_px(FIELD_PAD);
    let popup_icon_sz = ui_px(POPUP_ICON_SIZE);

    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);
    let action_bg = mix(bg, colors.norm_fg, 0.09);
    let field_bg = mix(bg, 0x0000_0000, 0.35);
    let (w, h) = (layout.width, layout.height);

    let mut pixels = vec![bg; w as usize * h as usize];
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, h as i32 - 1, w, 1, border);
    FontSet::fill_rect(&mut pixels, w, h, 0, 0, 1, h, border);
    FontSet::fill_rect(&mut pixels, w, h, w as i32 - 1, 0, 1, h, border);

    let text_y = |top: i32| top + (layout.row_h.saturating_sub(font.height) / 2) as i32 - 1;
    let text_x = (pad + icon_col) as i32;

    let top = layout.row_top(0);
    let icon_y = top + (layout.row_h.saturating_sub(popup_icon_sz) / 2) as i32;
    font.draw_icon_fitted(
        &mut pixels,
        w,
        h,
        pad as i32,
        icon_y,
        popup_icon_sz,
        popup_icon_sz,
        ICON_LOCK.chars().next().unwrap_or(' '),
        colors.sel_fg,
    );
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        text_x,
        text_y(top),
        (w - pad).saturating_sub(text_x as u32),
        0,
        &format!("Connect to {ssid}"),
        colors.sel_fg,
    );

    let top = layout.row_top(1);
    let field_w = w - 2 * pad;
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        pad as i32,
        top,
        field_w,
        layout.row_h,
        accent,
    );
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        pad as i32 + 1,
        top + 1,
        field_w - 2,
        layout.row_h - 2,
        field_bg,
    );
    let inner_w = field_w.saturating_sub(2 * field_pad);
    let bullet_w = font.text_width("\u{2022}").max(1);
    let capacity = (inner_w.saturating_sub(4) / bullet_w) as usize;
    let shown = masked(text, capacity);
    let field_x = (pad + field_pad) as i32;
    let caret_x = if text.is_empty() {
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            field_x + 4,
            text_y(top),
            inner_w,
            0,
            "Password",
            dim,
        );
        field_x
    } else {
        font.draw_text_at(
            &mut pixels,
            w,
            h,
            field_x,
            text_y(top),
            inner_w,
            0,
            &shown,
            colors.sel_fg,
        );
        field_x + font.text_width(&shown) as i32 + 1
    };
    FontSet::fill_rect(
        &mut pixels,
        w,
        h,
        caret_x,
        top + 4,
        1,
        layout.row_h.saturating_sub(8),
        colors.sel_fg,
    );

    let top = layout.row_top(2);
    font.draw_text_at(
        &mut pixels,
        w,
        h,
        pad as i32,
        text_y(top),
        w - 2 * pad,
        0,
        "Enter to connect \u{b7} Esc to cancel",
        dim,
    );

    let top = layout.row_top(3);
    let ready = !text.is_empty();
    for (i, (bx, bw)) in layout.buttons().into_iter().enumerate() {
        let (label, face, fg) = if i == 0 {
            if ready {
                ("Connect", accent, colors.sel_fg)
            } else {
                ("Connect", action_bg, dim)
            }
        } else {
            ("Cancel", action_bg, colors.norm_fg)
        };
        FontSet::fill_rect(&mut pixels, w, h, bx, top, bw, layout.row_h, face);
        round_corners(&mut pixels, w, h, bx, top, bw, layout.row_h, bg);
        let tw = font.text_width(label);
        let tx = bx + (bw.saturating_sub(tw) / 2) as i32;
        font.draw_text_at(&mut pixels, w, h, tx, text_y(top), tw + 2, 0, label, fg);
    }

    let mut image = Image::allocate_native(w as u16, h as u16, root_depth, conn.setup())?;
    write_pixels(&mut image, &pixels);
    present::put_image(conn, window, gc, root_depth, &image)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// Wi-Fi password entered in the prompt. Kept as bytes and wiped on drop
/// (and on Ctrl+U clear) so the secret does not linger in freed heap; it
/// reaches nmcli over stdin, never argv.
pub(crate) struct SecretText(Vec<u8>);

impl SecretText {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn push_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.0.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    }

    fn pop_char(&mut self) {
        while matches!(self.0.last(), Some(b) if b & 0b1100_0000 == 0b1000_0000) {
            self.0.pop();
        }
        self.0.pop();
    }

    fn clear(&mut self) {
        self.zeroize();
        self.0.clear();
    }

    fn zeroize(&mut self) {
        self.0.fill(0);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn char_count(&self) -> usize {
        self.as_str().chars().count()
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for SecretText {
    fn drop(&mut self) {
        self.zeroize();
    }
}

fn prompt_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    font: &FontSet,
    map: &KeyMap,
    layout: &PromptLayout,
    ssid: &str,
    root_depth: u8,
) -> Result<Option<SecretText>> {
    let mut text = SecretText::new();
    loop {
        draw_prompt(
            conn,
            gc,
            window,
            font,
            layout,
            ssid,
            text.as_str(),
            root_depth,
        )?;
        conn.flush()?;
        match conn.wait_for_event()? {
            Event::KeyPress(e) => {
                let key_state = u16::from(e.state);
                let clean = key_state & CLEANMASK;
                let caps_letter = key_state & LOCK != 0
                    && map
                        .lookup(e.detail, 0)
                        .and_then(char::from_u32)
                        .is_some_and(char::is_alphabetic);
                let level = u8::from(key_state & SHIFT != 0 || caps_letter);
                let sym = map
                    .lookup(e.detail, level)
                    .or_else(|| map.lookup(e.detail, 0))
                    .unwrap_or(0);
                if clean & CONTROL != 0 {
                    match sym {
                        ASCII_U | 0x0055 => text.clear(),
                        0x0063 | 0x0043 => return Ok(None),
                        _ => {}
                    }
                    continue;
                }
                match sym {
                    XK_ESCAPE => return Ok(None),
                    XK_RETURN | XK_KP_ENTER => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    XK_BACKSPACE => {
                        text.pop_char();
                    }
                    _ => {
                        if clean & MOD4 == 0 {
                            if let Some(c) = keysym_to_char(sym) {
                                if !c.is_control() && text.char_count() < MAX_PASSWORD_LEN {
                                    text.push_char(c);
                                }
                            }
                        }
                    }
                }
            }
            Event::ButtonPress(e) => {
                let (x, y) = (i32::from(e.event_x), i32::from(e.event_y));
                if e.event != window || !layout.contains(x, y) {
                    relay_click_to_wm(conn, window, &e);
                    return Ok(None);
                }
                match layout.hit(x, y) {
                    PromptHit::Connect => {
                        if !text.is_empty() {
                            return Ok(Some(text));
                        }
                    }
                    PromptHit::Cancel => return Ok(None),
                    PromptHit::Nothing => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => return Ok(None),
            Event::DestroyNotify(e) if e.window == window => return Ok(None),
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn prompt_wifi_password(
    conn: &RustConnection,
    screen: &Screen,
    gc: Gcontext,
    font: &FontSet,
    map: &KeyMap,
    area: Rect,
    invocation: &CalendarInvocation,
    ssid: &str,
) -> Result<Option<SecretText>> {
    let (screen_w, screen_h) = (
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    );
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
    let layout = PromptLayout::new(font.height, available_width);
    let m = Metrics {
        width: layout.width,
        height: layout.height,
        rows: Vec::new(),
    };
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );
    let window = open_popup_window(conn, screen, x, y, layout.width, layout.height)?;
    let result = {
        let _session = PopupSession::acquire(
            conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
        )?;
        prompt_loop(
            conn,
            gc,
            window,
            font,
            map,
            &layout,
            ssid,
            screen.root_depth,
        )
    };
    let _ = conn.destroy_window(window);
    let _ = conn.flush();
    result
}

fn open_popup_window(
    conn: &RustConnection,
    screen: &Screen,
    x: i16,
    y: i16,
    width: u32,
    height: u32,
) -> Result<Window> {
    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        screen.root,
        x,
        y,
        width.min(u32::from(u16::MAX)) as u16,
        height.min(u32::from(u16::MAX)) as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON1_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        NET_WM_CLASS.len() as u32,
        NET_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        NET_TITLE.len() as u32,
        NET_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    Ok(window)
}

fn bt_device_icon(d: &BtDevice) -> &'static str {
    let i = d.icon.as_str();
    if i.contains("headset") || i.contains("headphone") {
        ICON_HEADPHONES
    } else if i.contains("speaker") || i == "audio-card" {
        ICON_SPEAKER
    } else if i.contains("keyboard") {
        "\u{f030c}"
    } else if i.contains("mouse") {
        "\u{f037d}"
    } else if i.contains("phone") {
        "\u{f10b}"
    } else if i.contains("computer") || i.contains("laptop") {
        "\u{f108}"
    } else {
        bluetooth::ICON_BT
    }
}

const BT_LOW_BATTERY_PERCENT: u8 = 20;

pub(crate) fn bt_battery_is_low(battery: Option<u8>) -> bool {
    battery.is_some_and(|percent| percent <= BT_LOW_BATTERY_PERCENT)
}

fn push_bt_device(lines: &mut Vec<Line>, d: &BtDevice, pending: Option<&PendingOp>) {
    let action = if let Some(op) = pending.filter(|op| op.addr == d.addr) {
        op.label.to_owned()
    } else if d.connected {
        "Disconnect".to_owned()
    } else if d.paired {
        "Connect".to_owned()
    } else {
        "Pair".to_owned()
    };
    let detail = match d.battery {
        Some(b) if bt_battery_is_low(Some(b)) => format!("LOW \u{b7} {b}% \u{b7} {action}"),
        Some(b) if d.connected => format!("{action} \u{b7} {b}%"),
        _ => action,
    };
    let kind = if bt_battery_is_low(d.battery) {
        Kind::BtDeviceLowBattery
    } else if d.connected {
        Kind::BtDeviceActive
    } else {
        Kind::BtDevice
    };
    let mut row = line_detail(kind, bt_device_icon(d), d.name.clone(), detail);
    row.id = d.addr.clone();
    lines.push(row);
}

fn build_bluetooth_lines(state: Option<&BtState>, pending: Option<&PendingOp>) -> Vec<Line> {
    // No adapter: the network popup simply has no Bluetooth section.
    let Some(state) = state else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    let icon = if !state.powered {
        bluetooth::ICON_BT_OFF
    } else if state.devices.iter().any(|d| d.connected) {
        bluetooth::ICON_BT_CONNECTED
    } else {
        bluetooth::ICON_BT
    };
    lines.push(line_detail(
        Kind::BluetoothHeader,
        icon,
        "Bluetooth",
        if state.powered { "On" } else { "Off" },
    ));
    if !state.powered {
        lines.push(line(Kind::Dim, "", "Bluetooth is off"));
        return lines;
    }
    let paired: Vec<&BtDevice> = state.devices.iter().filter(|d| d.paired).collect();
    let nearby: Vec<&BtDevice> = state.devices.iter().filter(|d| !d.paired).collect();
    if !paired.is_empty() {
        lines.push(line(Kind::Header, bluetooth::ICON_BT, "Paired devices"));
        for d in &paired {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if !nearby.is_empty() {
        lines.push(line(Kind::Header, ICON_SEARCH, "Nearby devices"));
        for d in &nearby {
            push_bt_device(&mut lines, d, pending);
        }
    }
    if paired.is_empty() && nearby.is_empty() {
        lines.push(line(Kind::Dim, "", "No devices found"));
    }
    if state.discovering {
        lines.push(line(Kind::Dim, ICON_SEARCH, "Scanning for devices..."));
    } else {
        lines.push(line(Kind::BluetoothScan, "", "Scan for devices"));
    }
    if !paired.is_empty() {
        lines.push(line(Kind::Dim, "", "Right-click a device to forget it"));
    }
    lines
}

fn stop_scan(scan: &mut Option<Child>) {
    if let Some(mut child) = scan.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

pub fn parse_cli(args: &[String]) -> Option<Result<(PopupMode, CalendarInvocation)>> {
    let mode = match args.first().map(String::as_str)? {
        "--network" => PopupMode::Network,
        "--volume" => PopupMode::Volume,
        "--system" => PopupMode::System,
        _ => return None,
    };
    Some(parse_args(&args[1..]).map(|invocation| (mode, invocation)))
}

/// Everything the status popups read from the system in one pass.
type PopupData = (
    Option<Vec<Device>>,
    Vec<AccessPoint>,
    Panel,
    Vec<Output>,
    Option<BtState>,
);

pub fn run(mode: PopupMode, invocation: CalendarInvocation) -> Result<()> {
    exit_when_orphaned();
    let read_data: Arc<dyn Fn() -> PopupData + Send + Sync> = Arc::new(move || {
        let want_network = mode == PopupMode::Network;
        let want_volume = mode == PopupMode::Volume;
        let want_brightness = mode == PopupMode::System;
        let want_battery = mode == PopupMode::System;
        let (devices, wifi_enabled, mut aps, vol, mic, bright, battery, outputs, bt) =
            thread::scope(|scope| {
                let devices_task = scope.spawn(move || {
                    if !want_network {
                        return None;
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "DEVICE,TYPE,STATE,CONNECTION",
                        "device",
                        "status",
                    ])
                    .map(|text| parse_devices(&text))
                });
                let wifi_task = scope.spawn(move || {
                    if want_network {
                        read_wifi_enabled()
                    } else {
                        None
                    }
                });
                let aps_task = scope.spawn(move || {
                    if !want_network {
                        return Vec::new();
                    }
                    nmcli(&[
                        "-t",
                        "-f",
                        "IN-USE,SSID,SIGNAL,SECURITY",
                        "device",
                        "wifi",
                        "list",
                        "--rescan",
                        "no",
                    ])
                    .map(|text| parse_access_points(&text))
                    .unwrap_or_default()
                });
                let volume_task =
                    scope.spawn(move || if want_volume { read_volume() } else { None });
                let microphone_task =
                    scope.spawn(move || if want_volume { read_microphone() } else { None });
                let brightness_task = scope.spawn(move || {
                    if want_brightness {
                        read_brightness()
                    } else {
                        None
                    }
                });
                let battery_task =
                    scope.spawn(move || if want_battery { read_battery() } else { None });
                let bluetooth_task = scope.spawn(move || {
                    if want_network {
                        bluetooth::read_state()
                    } else {
                        None
                    }
                });
                let outputs_task = scope.spawn(move || {
                    if want_volume {
                        read_outputs()
                    } else {
                        Vec::new()
                    }
                });

                (
                    devices_task.join().ok().flatten(),
                    wifi_task.join().ok().flatten(),
                    aps_task.join().unwrap_or_default(),
                    volume_task.join().ok().flatten(),
                    microphone_task.join().ok().flatten(),
                    brightness_task.join().ok().flatten(),
                    battery_task.join().ok().flatten(),
                    outputs_task.join().unwrap_or_default(),
                    bluetooth_task.join().ok().flatten(),
                )
            });
        if wifi_enabled == Some(false) {
            aps.clear();
        }
        let panel = Panel {
            vol,
            mic,
            bright,
            battery,
            wifi_enabled,
        };
        (devices, aps, panel, outputs, bt)
    });
    // Start the (sometimes slow) helper queries while the X connection and
    // font are being prepared. The popup window is mapped before joining this
    // thread, so a slow `nmcli`/`pactl` never hides the popup.
    let data_thread = {
        let read_data = Arc::clone(&read_data);
        thread::Builder::new()
            .name("dwm-rs-popup-data".into())
            .spawn(move || read_data())
            .ok()
    };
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

    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(ui_font_px(FONT_PX)))?;
    let available_width = area.w.saturating_sub(ui_px(EDGE_GAP).saturating_mul(2));
    // Show a small placeholder immediately. The real content replaces it as
    // soon as the background data read finishes.
    let mut lines = vec![line(Kind::Dim, "", "Loading...")];
    let mut m = Metrics::new(&font, &lines, available_width);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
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
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::BUTTON1_MOTION
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        NET_WM_CLASS.len() as u32,
        NET_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        NET_TITLE.len() as u32,
        NET_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;
    conn.flush()?;

    // The window is visible now. If the helper thread is still running, paint
    // the placeholder so the user gets immediate feedback instead of a blank
    // box while `nmcli` or `pactl` finishes.
    if data_thread
        .as_ref()
        .is_some_and(|handle| !handle.is_finished())
    {
        let placeholder = Panel {
            vol: None,
            mic: None,
            bright: None,
            battery: None,
            wifi_enabled: None,
        };
        draw(
            &conn,
            gc,
            window,
            &font,
            &m,
            &lines,
            placeholder,
            None,
            screen.root_depth,
        )?;
        conn.flush()?;
    }

    let (mut devices, mut aps, mut panel, mut outputs, mut bt_state) = match data_thread {
        Some(handle) => handle.join().unwrap_or_else(|_| read_data()),
        None => read_data(),
    };
    if mode == PopupMode::Network && panel.wifi_enabled == Some(true) {
        start_wifi_rescan();
    }
    let bt_pending = bluetooth::Pending::default();
    let mut bt_scan: Option<Child> = None;
    lines = build_popup(
        mode,
        devices.as_deref(),
        &aps,
        panel,
        &outputs,
        bt_state.as_ref(),
        None,
    );
    m = Metrics::new(&font, &lines, available_width);
    let (x, y) = popup_origin(
        area,
        invocation.bottom,
        invocation.anchor_center,
        &m,
        screen_w,
        screen_h,
    );
    conn.configure_window(
        window,
        &ConfigureWindowAux::new()
            .x(i32::from(x))
            .y(i32::from(y))
            .width(m.width.min(u32::from(u16::MAX)))
            .height(m.height.min(u32::from(u16::MAX)))
            .stack_mode(StackMode::ABOVE),
    )?;
    conn.flush()?;

    // Input that arrived while the placeholder was visible was aimed at a
    // window without its real content. Drop it instead of applying it to the
    // buttons/rows that are about to appear under the pointer.
    for _ in 0..64 {
        if conn.poll_for_event()?.is_none() {
            break;
        }
    }

    let map = keymap(&conn)?;
    let session = PopupSession::acquire(
        &conn,
        window,
        EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::BUTTON1_MOTION,
    )?;
    let result = loop {
        let watch = WorkspaceWatch::new(&conn, screen.root);
        let changed = || {
            let (d, a, p, o, b) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            build_popup(mode, d.as_deref(), &a, p, &o, b.as_ref(), pending.as_ref()) != lines
        };
        let outcome = popup_loop(
            &conn,
            gc,
            window,
            &font,
            &map,
            &m,
            mode,
            &lines,
            &aps,
            devices.as_deref(),
            &mut panel,
            screen.root_depth,
            watch,
            (mode == PopupMode::Network).then_some(&changed as &dyn Fn() -> bool),
        );
        // Everything below keeps the popup open and redraws the same window.
        let rebuild = matches!(
            &outcome,
            Ok(Some(
                PopupAction::ToggleWifi(_)
                    | PopupAction::Refresh
                    | PopupAction::BluetoothToggle(_)
                    | PopupAction::BluetoothScan
                    | PopupAction::BluetoothDevice(_)
                    | PopupAction::BluetoothForget(_)
            ))
        );
        if rebuild {
            if let Ok(Some(action)) = &outcome {
                match action {
                    PopupAction::ToggleWifi(enabled) => {
                        if let Err(err) = run_wifi_toggle(*enabled) {
                            report_action_error("Wi-Fi", err);
                        }
                        if *enabled {
                            start_wifi_rescan();
                            thread::sleep(WIFI_TOGGLE_SETTLE);
                        }
                    }
                    PopupAction::BluetoothToggle(on) => {
                        stop_scan(&mut bt_scan);
                        if let Err(err) = bluetooth::set_power(*on) {
                            report_action_error("Bluetooth", err);
                        }
                    }
                    PopupAction::BluetoothScan => {
                        stop_scan(&mut bt_scan);
                        bt_scan = bluetooth::start_scan().ok();
                    }
                    PopupAction::BluetoothForget(addr) => {
                        if let Err(err) = bluetooth::forget(addr) {
                            report_action_error("Forget device", err);
                        }
                    }
                    PopupAction::BluetoothDevice(addr) => {
                        let device = bt_state
                            .as_ref()
                            .and_then(|s| s.devices.iter().find(|d| d.addr == *addr))
                            .cloned();
                        if let Some(device) = device {
                            // Connecting while a scan runs is unreliable on
                            // many adapters, so the scan stops first.
                            stop_scan(&mut bt_scan);
                            let addr = addr.clone();
                            if device.connected {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Disconnecting...",
                                    "Bluetooth disconnect",
                                    bluetooth::disconnect,
                                );
                            } else if device.paired {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Connecting...",
                                    "Bluetooth connect",
                                    bluetooth::connect,
                                );
                            } else {
                                bluetooth::spawn_op(
                                    &bt_pending,
                                    addr,
                                    "Pairing...",
                                    "Bluetooth pairing",
                                    bluetooth::pair_and_connect,
                                );
                            }
                        }
                    }
                    _ => {}
                }
            }
            (devices, aps, panel, outputs, bt_state) = read_data();
            let pending = bluetooth::pending_op(&bt_pending);
            lines = build_popup(
                mode,
                devices.as_deref(),
                &aps,
                panel,
                &outputs,
                bt_state.as_ref(),
                pending.as_ref(),
            );
            m = Metrics::new(&font, &lines, available_width);
            let (x, y) = popup_origin(
                area,
                invocation.bottom,
                invocation.anchor_center,
                &m,
                screen_w,
                screen_h,
            );
            conn.configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(i32::from(x))
                    .y(i32::from(y))
                    .width(m.width.min(u32::from(u16::MAX)))
                    .height(m.height.min(u32::from(u16::MAX))),
            )?;
            continue;
        }
        break outcome;
    };
    drop(session);
    stop_scan(&mut bt_scan);

    match result? {
        Some(PopupAction::EditConnections) => {
            match Command::new(DEFAULT_CONFIG.connection_editor)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => reap_in_background(child),
                Err(err) => report_action_error(
                    "Edit connections",
                    anyhow!(
                        "could not start {}: {err}",
                        DEFAULT_CONFIG.connection_editor
                    ),
                ),
            }
        }
        Some(PopupAction::ConnectWifi(ssid)) => {
            let _ = conn.destroy_window(window);
            let _ = conn.flush();
            match try_wifi_connect(&ssid) {
                Ok(true) => {}
                Ok(false) => {
                    let secured = aps.iter().any(|ap| {
                        ap.ssid == ssid && !(ap.security.is_empty() || ap.security == "--")
                    });
                    if secured {
                        match prompt_wifi_password(
                            &conn,
                            &screen,
                            gc,
                            &font,
                            &map,
                            area,
                            &invocation,
                            &ssid,
                        ) {
                            Ok(Some(password)) => {
                                if let Err(err) = connect_with_password(&ssid, password.as_bytes())
                                {
                                    report_action_error("Connect to Wi-Fi", err);
                                }
                            }
                            Ok(None) => {}
                            Err(err) => report_action_error("Connect to Wi-Fi", err),
                        }
                    } else {
                        report_action_error(
                            "Connect to Wi-Fi",
                            anyhow!("could not connect to {ssid}"),
                        );
                    }
                }
                Err(err) => report_action_error("Connect to Wi-Fi", err),
            }
        }
        Some(PopupAction::DisconnectWifi { device, ssid }) => {
            if let Err(err) = run_wifi_disconnect(device.as_deref(), &ssid) {
                report_action_error("Disconnect Wi-Fi", err);
            }
        }
        Some(PopupAction::Power(action)) => {
            if let Err(err) = run_power(action) {
                report_action_error(action.label(), err);
            }
        }
        Some(PopupAction::SetOutput(id)) => {
            if let Err(err) = run_set_output(&id) {
                report_action_error("Audio output", err);
            }
        }
        Some(
            PopupAction::BluetoothToggle(_)
            | PopupAction::BluetoothScan
            | PopupAction::BluetoothDevice(_)
            | PopupAction::BluetoothForget(_)
            | PopupAction::Refresh
            | PopupAction::ToggleWifi(_),
        )
        | None => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::SecretText;

    #[test]
    fn secret_text_edits_by_char_and_clears() {
        let mut secret = SecretText::new();
        assert!(secret.is_empty());
        secret.push_char('a');
        secret.push_char('é');
        assert_eq!(secret.as_str(), "aé");
        assert_eq!(secret.char_count(), 2);
        secret.pop_char();
        assert_eq!(secret.as_str(), "a");
        secret.push_char('🔑');
        secret.pop_char();
        assert_eq!(secret.as_str(), "a");
        secret.clear();
        assert!(secret.is_empty());
        assert_eq!(secret.as_bytes(), b"");
    }
}
