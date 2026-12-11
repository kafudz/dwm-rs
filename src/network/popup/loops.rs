//! Popup event loops: network/system popups and the Wi-Fi password prompt.

use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) fn popup_loop(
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

pub(super) fn prompt_loop(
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
pub(super) fn prompt_wifi_password(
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

pub(super) fn open_popup_window(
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

pub(super) fn bt_device_icon(d: &BtDevice) -> &'static str {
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

pub(super) fn push_bt_device(lines: &mut Vec<Line>, d: &BtDevice, pending: Option<&PendingOp>) {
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

pub(super) fn build_bluetooth_lines(
    state: Option<&BtState>,
    pending: Option<&PendingOp>,
) -> Vec<Line> {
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

pub(super) fn stop_scan(scan: &mut Option<Child>) {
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
    pub(super) fn secret_text_edits_by_char_and_clears() {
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
