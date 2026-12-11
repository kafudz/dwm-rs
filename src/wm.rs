//! Window-manager lifecycle and commands.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};

use anyhow::{anyhow, Result};
use slab::Slab;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{ConnectionExt as RandrConnectionExt, NotifyMask as RandrNotifyMask};
use x11rb::protocol::xproto::{
    ButtonIndex, ChangeWindowAttributesAux, ConfigureNotifyEvent, ConfigureWindowAux,
    ConnectionExt, EventMask, GrabMode, GrabStatus, InputFocus, MapState, ModMask, StackMode,
    Window,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::atom::Atoms;
use crate::bar::{Bar, CenterModuleLayout, PopupAnchor};
use crate::client::{Client, SizeHints};
use crate::compositor::Compositor;
use crate::config::Config;
use crate::event;
use crate::keys::{Action, Direction, KeyMap, MenuMode, CLEANMASK, LOCK, MOD2};
use crate::layout::{self, LayoutKind};
use crate::modules::{decode_modules, ModuleValue};
use crate::monitor::Monitor;
use crate::network::{status_label_kind, StatusIcon};
use crate::rules;
use crate::systray::Systray;
use crate::util::{effective_status_width, resolve_status_text, Rect, NUM_TAGS, TAGMASK};

/// First and longest delay before a failed compositor is rebuilt, how long a
/// rebuilt one must run to count as stable, and how many rebuilds in a row are
/// tried before giving up.
const COMPOSITOR_RETRY_MIN: Duration = Duration::from_millis(500);
const COMPOSITOR_RETRY_MAX: Duration = Duration::from_secs(10);
const COMPOSITOR_STABLE_AFTER: Duration = Duration::from_secs(60);
const COMPOSITOR_MAX_ATTEMPTS: u8 = 8;

fn next_compositor_backoff(current: Duration) -> Duration {
    (current * 2).min(COMPOSITOR_RETRY_MAX)
}

/// Maximum idle time between child-state checks while a popup is alive.
/// The X11 socket is polled by the kernel, so this timeout does not spin a CPU.
const CHILD_CLEANUP_INTERVAL: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 250_000_000,
};

/// X11 borders on 32-bit ARGB clients use the high byte as alpha. Configured
/// colours are plain RGB with alpha 0, which makes Chromium's border invisible
/// under a compositor. Force full opacity without changing the visible colour.
const fn opaque_border(color: u32) -> u32 {
    color | 0xff00_0000
}

/// Whether a ConfigureWindow request changes the window's backing-surface
/// geometry. Position-only moves do not require resetting bit gravity.
fn client_geometry_requires_forget(old: Rect, old_border: u16, new: Rect, new_border: u16) -> bool {
    old.w != new.w || old.h != new.h || old_border != new_border
}

/// Maximum frequency for mouse-driven X11 geometry updates. A 60 Hz cap is a
/// good default for ordinary displays; higher polling-rate mice still get
/// their newest queued position, but do not force hundreds of configure/flush
/// round trips per second. Zero falls back to the default 60 Hz rate.
fn mouse_frame_interval(refresh_rate: u32) -> Duration {
    let hz = if refresh_rate == 0 {
        60
    } else {
        refresh_rate.min(240)
    };
    Duration::from_nanos(1_000_000_000 / u64::from(hz))
}

/// Keep interactive geometry updates on a steady cadence without adding a full
/// frame of latency after every pointer event. An unconditional sleep added
/// after blocking for the next X event accumulates both waits (a 10 ms event
/// wait plus a 16 ms sleep produced an irregular ~38 Hz drag).
fn pace_mouse_frame(interval: Option<Duration>, last_frame: &mut Instant) {
    if let Some(interval) = interval {
        if let Some(remaining) = interval.checked_sub(last_frame.elapsed()) {
            if !remaining.is_zero() {
                std::thread::sleep(remaining);
            }
        }
        *last_frame = Instant::now();
    }
}

/// `/proc/self/exe` appends `" (deleted)"` after an in-place upgrade. Strip it
/// so restart execs the currently installed binary.
fn strip_deleted_suffix(path: PathBuf) -> PathBuf {
    let display = path.to_string_lossy();
    display
        .strip_suffix(" (deleted)")
        .map(PathBuf::from)
        .unwrap_or(path)
}

/// Read Caps Lock from the XKB extension. The core modifier bit on a key
/// event is ambiguous for the Caps key itself, so ask the server for the
/// current locked modifiers instead of tracking presses by hand.
fn caps_lock_active(conn: &RustConnection) -> Option<bool> {
    use x11rb::protocol::xkb;
    xkb::get_state(conn, u16::from(xkb::ID::USE_CORE_KBD))
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|state| u16::from(state.locked_mods) & LOCK != 0)
}

/// Subscribe to XKB lock-modifier changes. Plain Caps Lock key events go to
/// the focused client, not the WM, so polling key events cannot see the toggle;
/// `XkbStateNotify` is delivered directly to clients that select it.
fn watch_caps_lock(conn: &RustConnection) -> bool {
    use x11rb::protocol::xkb;
    // The extension must be initialised before event selection is honoured;
    // without this the server accepts the request but sends no notifications.
    if !xkb::use_extension(conn, 1, 0)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| reply.supported)
    {
        return false;
    }
    let state = xkb::StatePart::MODIFIER_LOCK | xkb::StatePart::MODIFIER_STATE;
    let selected = xkb::select_events(
        conn,
        u16::from(xkb::ID::USE_CORE_KBD),
        xkb::EventType::default(),
        xkb::EventType::default(),
        xkb::MapPart::default(),
        xkb::MapPart::default(),
        &xkb::SelectEventsAux {
            new_keyboard_notify: None,
            state_notify: Some(xkb::SelectEventsAuxStateNotify {
                affect_state: state,
                state_details: state,
            }),
            controls_notify: None,
            indicator_state_notify: None,
            indicator_map_notify: None,
            names_notify: None,
            compat_map_notify: None,
            bell_notify: None,
            action_message: None,
            access_x_notify: None,
            extension_device_notify: None,
        },
    )
    .is_ok();
    selected && conn.flush().is_ok()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupKind {
    Calendar,
    Menu,
    Network,
    Volume,
    /// Brightness, battery and the power/session buttons.
    System,
}

pub struct Wm {
    pub conn: RustConnection,
    pub root: Window,
    pub screen_num: usize,
    pub screen_rect: Rect,
    pub atoms: Atoms,
    pub config: &'static Config,
    pub clients: Slab<Client>,
    /// Reverse index from a client window to its slab key, so event dispatch
    /// does not have to scan every managed window.
    client_index: HashMap<Window, usize>,
    pub monitors: Vec<Monitor>,
    pub focused_monitor: usize,
    /// The client that actually has focus. This must not be derived from the
    /// stack: tag changes and restarts mutate the stack before focus is
    /// re-assigned, and passive click-to-focus grabs follow this value.
    focused: Option<usize>,
    pub bar: Bar,
    pub keymap: KeyMap,
    /// Built-in compositor. `None` means direct rendering, either because the
    /// feature is disabled in `Config` or because the server cannot support it.
    pub compositor: Option<Compositor>,
    pub systray: Option<Systray>,
    pub wm_check: Window,
    pub running: bool,
    /// Detects Linux suspend/resume without a polling thread.
    resume_detector: crate::power::ResumeDetector,
    /// When a compositor that failed at run time is next rebuilt, and the
    /// delay that follows if that attempt fails too.
    compositor_retry: Option<Instant>,
    compositor_backoff: Duration,
    compositor_started: Option<Instant>,
    compositor_attempts: u8,
    /// Whether RandR is usable for monitor discovery. Cached at startup so a
    /// transient protocol error cannot make monitors disappear on refresh.
    randr: bool,
    /// Only one built-in popup may own the keyboard/pointer grabs at a time.
    popup_child: Option<(PopupKind, Child)>,
    /// Bar icon that opened the active popup, and the monitor it sits on.
    active_popup: Option<(usize, PopupAnchor)>,
    /// Events that arrived while a pointer grab was active. The nested grab
    /// loop consumes motion/release events and defers everything else so the
    /// main dispatch loop still sees it. Those events have already been fed to
    /// the compositor and must use the policy-only dispatcher.
    deferred_events: VecDeque<Event>,
    /// A root-window click grab is installed while a dismissible popup is
    /// mapped, so a click outside it can close it.
    popup_grab: bool,
    /// True while adopting windows that already existed at startup (a
    /// restart): they keep their workspace and position.
    restoring: bool,
    /// Formatted local time drawn in the available clock slot of every bar;
    /// refreshed once a minute by [`Wm::update_clock`].
    pub clock_text: String,
    /// Mirrors the server's XKB Caps Lock state for the bar indicator.
    caps_lock: bool,
    /// Runtime hide-vacant-tags state, seeded from `Config::hide_vacant_tags`
    /// and flipped by `Action::ToggleVacantTags`.
    hide_vacant_tags: bool,
    /// 1 Hz blink phase for urgent tags in the bar; toggled by the clock
    /// ticker (`update_clock`).
    urgent_blink: bool,
    /// Network/volume/power labels drawn in the right-side controls, left of
    /// the external status area; published by the ticker thread, empty until
    /// the first poll.
    pub network_text: String,
    /// Raw ticker property, retained to detect updates and support older WMs.
    system_text: String,
    /// Structured module values used by the native bar renderer and hit tester.
    system_modules: Vec<ModuleValue>,
}

/// Centre of a client's outer rectangle, doubled to stay in integers.
fn doubled_centre(client: &Client) -> (i64, i64) {
    let w = i64::from(client.geom.w) + 2 * i64::from(client.border_width);
    let h = i64::from(client.geom.h) + 2 * i64::from(client.border_width);
    (
        2 * i64::from(client.geom.x) + w,
        2 * i64::from(client.geom.y) + h,
    )
}

/// Score a candidate centre relative to the current one: `Some` only when
/// the candidate lies strictly in `dir`'s half-plane. Lower is nearer
/// (primary-axis distance plus perpendicular offset).
fn directional_score(cur: (i64, i64), cand: (i64, i64), dir: Direction) -> Option<i64> {
    let dx = cand.0 - cur.0;
    let dy = cand.1 - cur.1;
    let (primary, perpendicular) = match dir {
        Direction::Right if dx > 0 => (dx, dy),
        Direction::Left if dx < 0 => (-dx, dy),
        Direction::Down if dy > 0 => (dy, dx),
        Direction::Up if dy < 0 => (-dy, dx),
        _ => return None,
    };
    Some(primary + perpendicular.abs())
}

impl Wm {
    pub fn new(config: &'static Config) -> Result<Self> {
        // Inherited children must be registered before this WM instance can
        // launch new processes; otherwise an exec-restart could leave them
        // unreaped. Propagate initialization/adoption failures instead of
        // silently discarding the reaper's Result.
        crate::children::adopt_inherited_children()?;
        let (conn, screen_num) = x11rb::connect(None)?;
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .cloned()
            .ok_or_else(|| anyhow!("X screen {screen_num} missing from connection setup"))?;
        let root = screen.root;
        let screen_rect = Rect::new(
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        );

        // WM selection handshake: claiming SUBSTRUCTURE_REDIRECT fails if
        // another WM already owns it.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::SUBSTRUCTURE_REDIRECT
                    | EventMask::SUBSTRUCTURE_NOTIFY
                    | EventMask::BUTTON_PRESS
                    | EventMask::ENTER_WINDOW
                    | EventMask::STRUCTURE_NOTIFY
                    | EventMask::PROPERTY_CHANGE,
            ),
        )?
        .check()
        .map_err(|_| anyhow!("another window manager is already running"))?;

        let atoms = Atoms::new(&conn)?;
        // Keep the last published icon sequence visible immediately on a WM
        // restart. The status ticker republishes it shortly afterwards, but
        // the bar must not start with an empty (and therefore unclickable)
        // status-icon region while that background connection is starting.
        let initial_network_text = atoms
            .get_text_opt(&conn, root, atoms.network_status)
            .unwrap_or_default();
        let initial_system_text = atoms
            .get_text_opt(&conn, root, atoms.system_status)
            .unwrap_or_default();

        // Upstream `setup()` gives the root window a left_ptr cursor; without
        // one the pointer can be invisible. The core "cursor" font needs no
        // extra crate features or theme files.
        set_root_cursor(&conn, root);

        let wm_check = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            wm_check,
            root,
            0,
            0,
            1,
            1,
            0,
            x11rb::protocol::xproto::WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &x11rb::protocol::xproto::CreateWindowAux::new()
                .override_redirect(1)
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        )?;

        // Same order and membership as upstream's `netatom[NetLast]` array.
        let supported = [
            atoms.net_supported,
            atoms.net_wm_name,
            atoms.net_wm_state,
            atoms.net_supporting_wm_check,
            atoms.net_system_tray_s0,
            atoms.net_system_tray_opcode,
            atoms.net_system_tray_orientation,
            atoms.net_wm_state_fullscreen,
            atoms.net_active_window,
            atoms.net_wm_window_type,
            atoms.net_wm_window_type_dialog,
            atoms.net_client_list,
        ];
        atoms.set_atom(&conn, root, atoms.net_supported, &supported)?;
        atoms.set_u32(
            &conn,
            root,
            atoms.net_number_of_desktops,
            &[config.tags.len() as u32],
        )?;
        atoms.set_u32(&conn, root, atoms.net_current_desktop, &[0])?;

        let mut names = Vec::new();
        for tag in config.tags {
            names.extend_from_slice(tag.as_bytes());
            names.push(0);
        }
        atoms.set_text(
            &conn,
            root,
            atoms.net_desktop_names,
            atoms.utf8_string,
            &names,
        )?;

        for win in [root, wm_check] {
            atoms.set_window(&conn, win, atoms.net_supporting_wm_check, &[wm_check])?;
        }
        atoms.set_utf8(&conn, wm_check, atoms.net_wm_name, "dwm-rs")?;

        let bar = Bar::create(&conn, screen_num, config)?;

        let keymap = conn
            .get_keyboard_mapping(
                conn.setup().min_keycode,
                conn.setup().max_keycode - conn.setup().min_keycode + 1,
            )?
            .reply()?;
        let keymap = KeyMap::new(
            conn.setup().min_keycode,
            keymap.keysyms_per_keycode,
            keymap.keysyms.clone(),
        );

        // Initialise XKB before querying its state so the first bar draw is
        // already correct, then subscribe to later lock-modifier changes.
        let _ = watch_caps_lock(&conn);
        let caps_lock = caps_lock_active(&conn).unwrap_or(false);

        // Probe once at startup. RandR is optional: a missing or broken
        // extension must never keep the WM from starting.
        let randr = cfg!(feature = "multi-monitor")
            && conn
                .query_extension(b"RANDR")
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.present);

        let bar_win = conn.generate_id()?;
        let mut monitor = Monitor::new(0, screen_rect, bar_win);
        monitor.master_count = config.master_count;
        monitor.master_factor = config.master_factor;
        monitor.showbar = config.show_bar;
        monitor.init_per_tag();

        let mut wm = Self {
            conn,
            root,
            screen_num,
            screen_rect,
            atoms,
            config,
            clients: Slab::new(),
            client_index: HashMap::new(),
            monitors: vec![monitor],
            focused_monitor: 0,
            focused: None,
            bar,
            keymap,
            compositor: None,
            systray: None,
            wm_check,
            running: true,
            randr,
            resume_detector: crate::power::ResumeDetector::new(),
            compositor_retry: None,
            compositor_backoff: COMPOSITOR_RETRY_MIN,
            compositor_started: None,
            compositor_attempts: 0,
            popup_child: None,
            active_popup: None,
            deferred_events: VecDeque::new(),
            popup_grab: false,
            restoring: false,
            caps_lock,
            hide_vacant_tags: config.hide_vacant_tags,
            urgent_blink: true,
            clock_text: crate::clock::clock_text(caps_lock),
            network_text: initial_network_text,
            system_modules: decode_modules(&initial_system_text).unwrap_or_default(),
            system_text: initial_system_text,
        };

        let _clock_ticker = crate::clock::spawn_ticker(
            root,
            wm.atoms.clock_tick,
            wm.atoms.network_status,
            wm.atoms.system_status,
            wm.atoms.utf8_string,
        )?;

        wm.create_bar_windows()?;
        wm.grab_keys()?;
        if wm.randr {
            let _ = wm.conn.randr_select_input(
                root,
                RandrNotifyMask::SCREEN_CHANGE
                    | RandrNotifyMask::CRTC_CHANGE
                    | RandrNotifyMask::OUTPUT_CHANGE,
            );
        }
        // Read what the previous process recorded before `update_geometry`
        // overwrites it with the defaults.
        let saved_tags = wm
            .atoms
            .get_u32(&wm.conn, wm.root, wm.atoms.dwm_selected_tags);
        wm.update_geometry()?;
        wm.systray = if cfg!(feature = "systray") {
            Systray::start(&wm.conn, &wm.atoms, wm.root, config)?
        } else {
            None
        };
        wm.restore_selected_tags(&saved_tags);
        wm.restoring = true;
        wm.scan()?;
        wm.restoring = false;
        wm.update_client_list()?;
        wm.update_focus()?;
        wm.update_status();
        wm.conn.flush()?;

        wm.start_compositor();
        if wm.compositor.is_some() {
            // The bar was painted before redirection. Repaint it into the
            // redirected storage and show the first complete frame.
            wm.draw_all_bars();
            wm.present_compositor();
            wm.conn.flush()?;
        }
        Ok(wm)
    }

    // ---------------------------------------------------------- compositor

    /// Start the built-in compositor when it is enabled and the server
    /// supports it. Failure leaves the normal direct-rendering path intact.
    fn start_compositor(&mut self) {
        if !self.config.compositor || self.compositor.is_some() {
            return;
        }
        match Compositor::new(&self.conn, self.root, self.screen_num) {
            Ok(compositor) => {
                // Existing windows were scanned before the compositor started.
                // Their default NorthWest bit gravity could have copied old
                // border pixels into their current backing pixmaps on earlier
                // resizes. Re-arm BitForget and request a complete repaint for
                // each one before the first composited frame is submitted.
                for window in self.clients.iter().map(|(_, client)| client.window) {
                    if let Err(error) = crate::compositor::prepare_existing_window_for_compositor(
                        &self.conn, window,
                    ) {
                        tracing::debug!(
                            window = window,
                            error = %error,
                            "could not prepare existing client for compositing"
                        );
                    }
                }

                crate::present::set_compositor_active(true);
                self.compositor = Some(compositor);
                self.compositor_started = Some(Instant::now());
                tracing::info!("built-in compositor enabled");
            }
            Err(err) => {
                tracing::warn!("built-in compositor unavailable: {err:#}");
                // A transient failure (X server still starting, another
                // compositor momentarily holding the selection, stale
                // post-resume driver resources) must not latch direct
                // rendering forever: `supervise_compositor` retries with
                // back-off until the attempt budget is spent.
                self.schedule_compositor_retry();
            }
        }
    }

    fn stop_compositor(&mut self) {
        if let Some(mut compositor) = self.compositor.take() {
            compositor.shutdown(&self.conn);
        }
        crate::present::set_compositor_active(false);
    }

    /// Rebuild a compositor that failed at run time (stalled Present, stale
    /// surfaces, runaway buffer allocation, a render error), with exponential
    /// back-off. Direct rendering keeps the screen usable in between.
    fn supervise_compositor(&mut self) {
        if self
            .compositor
            .as_ref()
            .is_some_and(Compositor::needs_restart)
        {
            let stable = self
                .compositor_started
                .is_some_and(|at| at.elapsed() >= COMPOSITOR_STABLE_AFTER);
            if stable {
                self.compositor_backoff = COMPOSITOR_RETRY_MIN;
                self.compositor_attempts = 0;
            }
            self.stop_compositor();
            self.compositor_started = None;
            self.schedule_compositor_retry();
            self.draw_all_bars();
            let _ = self.conn.flush();
            return;
        }
        let due = self.compositor_retry.is_some_and(|at| Instant::now() >= at);
        if !due || self.compositor.is_some() {
            return;
        }
        self.compositor_retry = None;
        self.start_compositor();
        if self.compositor.is_some() {
            self.compositor_started = Some(Instant::now());
            tracing::info!("compositor rebuilt after a failure");
            self.draw_all_bars();
            let _ = self.conn.flush();
        }
        // On failure `start_compositor` has already scheduled the next
        // retry with back-off.
    }

    fn schedule_compositor_retry(&mut self) {
        if !self.config.compositor {
            self.compositor_retry = None;
            return;
        }
        self.compositor_attempts = self.compositor_attempts.saturating_add(1);
        if self.compositor_attempts > COMPOSITOR_MAX_ATTEMPTS {
            tracing::warn!("compositor failed repeatedly; staying on direct rendering");
            self.compositor_retry = None;
            return;
        }
        self.compositor_retry = Some(Instant::now() + self.compositor_backoff);
        self.compositor_backoff = next_compositor_backoff(self.compositor_backoff);
    }

    /// Time until a scheduled compositor rebuild is due.
    fn compositor_retry_timeout(&self) -> Option<Duration> {
        self.compositor_retry
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    fn present_compositor(&mut self) {
        self.supervise_compositor();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.present_if_dirty(&self.conn);
        }
    }

    /// Check whether the machine resumed from suspend and rebuild X11 display
    /// resources. GPU pixmaps, Present buffers and sync fences can become stale
    /// across deep sleep even though the X connection itself remains open.
    pub(crate) fn check_for_resume(&mut self) {
        if !self.resume_detector.resumed() {
            return;
        }

        // A compositor that ran stably before suspend gets a fresh retry
        // budget: failures from before the suspend say nothing about the
        // post-resume driver state.
        let stable = self
            .compositor_started
            .is_some_and(|at| at.elapsed() >= COMPOSITOR_STABLE_AFTER);
        if stable {
            self.compositor_attempts = 0;
            self.compositor_backoff = COMPOSITOR_RETRY_MIN;
        }

        tracing::info!("system resume detected; rebuilding compositor resources");
        if let Err(error) = self.recover_after_resume() {
            tracing::warn!("display recovery after resume was incomplete: {error:#}");
            // Prefer correct direct rendering over a compositor that may still
            // reference invalid driver resources, and let supervision rebuild
            // it with back-off instead of waiting for the next resume.
            // (`start_compositor` already scheduled a retry when the restart
            // itself failed; schedule one here for failures at other steps.)
            self.stop_compositor();
            if self.compositor_retry.is_none() {
                self.schedule_compositor_retry();
            }
            self.draw_all_bars();
            let _ = self.conn.flush();
        }
    }

    fn recover_after_resume(&mut self) -> Result<()> {
        // Stop first: shutdown unredirects the old tree and releases the old
        // overlay, Present buffers, Render pictures, Damage objects and fences.
        self.stop_compositor();

        // Refresh the root drawable size before querying RandR. Some X servers
        // deliver the screen-change notification slightly after the first
        // post-resume input event.
        if let Some(geometry) = self
            .conn
            .get_geometry(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        {
            self.screen_rect =
                Rect::new(0, 0, u32::from(geometry.width), u32::from(geometry.height));
        } else {
            tracing::warn!("could not refresh root geometry after resume; retaining cached size");
        }

        if let Err(error) = self.update_geometry() {
            tracing::warn!("could not refresh monitor geometry after resume: {error:#}");
        }
        if let Some(caps_lock) = caps_lock_active(&self.conn) {
            self.caps_lock = caps_lock;
        }
        self.update_clock();
        self.update_status();
        if let Err(error) = self.refresh_systray() {
            tracing::warn!("could not refresh system tray after resume: {error:#}");
        }

        // Construct a completely new Composite/Present pipeline. This obtains
        // a fresh overlay, selection owner, redirected pixmaps, fences and
        // output buffers from the post-resume X server/driver state.
        self.start_compositor();
        if self.compositor.is_none() {
            // `start_compositor` schedules the supervised retry; report the
            // failure so the caller falls back to direct rendering meanwhile.
            return Err(anyhow::anyhow!(
                "compositor did not restart after resume (retry scheduled)"
            ));
        }
        self.draw_all_bars();
        self.present_compositor();
        self.conn.flush()?;
        Ok(())
    }

    // ---------------------------------------------------------------- setup

    fn create_bar_windows(&mut self) -> Result<()> {
        let showbar = self.config.show_bar;
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.showbar = showbar;
            mon.sync_geometry(bar_height, self.config.top_bar);
        }
        self.place_bar_windows()
    }

    /// Create/configure and map/unmap bar windows from each monitor's current
    /// `showbar` state. Geometry is derived from `full_geometry`, so repeated
    /// calls are idempotent.
    fn place_bar_windows(&mut self) -> Result<()> {
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            let (x, y, width) = (mon.full_geometry.x, mon.bar_y, mon.bar_width);
            let geometry = Rect::new(x, y, width, bar_height);
            if mon.bar_applied == Some((geometry, mon.showbar)) {
                continue;
            }
            if !mon.bar_created {
                self.bar.create_window(
                    &self.conn,
                    mon.bar_window,
                    self.root,
                    width,
                    x,
                    y,
                    self.config.colors.norm_bg,
                )?;
                mon.bar_created = true;
            } else {
                self.conn.configure_window(
                    mon.bar_window,
                    &ConfigureWindowAux::new()
                        .x(x)
                        .y(y)
                        .width(width)
                        .height(bar_height),
                )?;
            }
            if mon.showbar {
                self.conn.map_window(mon.bar_window)?;
            } else {
                self.conn.unmap_window(mon.bar_window)?;
            }
            mon.bar_applied = Some((geometry, mon.showbar));
        }
        Ok(())
    }

    fn grab_keys(&mut self) -> Result<()> {
        // Clear previous grabs so MappingNotify can safely re-grab. Button
        // grabs matter too: a stale root ANY/ANY grab can preempt every
        // client's click-to-focus grab after an exec-style restart.
        self.conn.ungrab_key(0u8, self.root, ModMask::ANY)?;
        self.conn
            .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)?;

        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        for binding in self.config.keys {
            for keycode in self.keymap.codes_for(binding.key) {
                for &lock in &locks {
                    self.conn.grab_key(
                        true,
                        self.root,
                        ModMask::from(binding.mods | lock),
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )?;
                }
            }
        }
        self.conn.flush()?;
        Ok(())
    }

    pub fn grab_buttons(&self, key: usize, focused: bool) -> Result<()> {
        let Some(client) = self.clients.get(key) else {
            return Ok(());
        };
        let locks = [0u16, LOCK, MOD2, LOCK | MOD2];
        self.conn
            .ungrab_button(ButtonIndex::ANY, client.window, ModMask::ANY)?;
        if !focused {
            // Click-to-focus, as upstream `grabbuttons()`: freeze the pointer
            // on any click in an unfocused client; the button handler focuses
            // it and replays the click to the application.
            self.conn.grab_button(
                false,
                client.window,
                EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
                GrabMode::SYNC,
                GrabMode::SYNC,
                x11rb::NONE,
                x11rb::NONE,
                ButtonIndex::ANY,
                ModMask::ANY,
            )?;
        }
        for binding in self.config.buttons {
            if binding.click != crate::keys::Click::ClientWin {
                continue;
            }
            for &lock in &locks {
                self.conn.grab_button(
                    false,
                    client.window,
                    EventMask::NO_EVENT,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    self.root,
                    x11rb::NONE,
                    binding.button.into(),
                    ModMask::from(binding.mods | lock),
                )?;
            }
        }
        Ok(())
    }

    fn scan(&mut self) -> Result<()> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let mut candidates = Vec::new();
        for window in children {
            let attrs = self
                .conn
                .get_window_attributes(window)
                .ok()
                .and_then(|c| c.reply().ok());
            if let Some(attrs) = attrs {
                if !attrs.override_redirect
                    && attrs.map_state == MapState::VIEWABLE
                    && !self.monitors.iter().any(|m| m.bar_window == window)
                {
                    candidates.push(window);
                }
            }
        }
        for window in candidates {
            let _ = self.manage(window);
        }
        Ok(())
    }

    // ----------------------------------------------------------- event loop

    pub fn run(&mut self) -> Result<()> {
        while self.running {
            let evt = match self.deferred_events.pop_front() {
                Some(evt) => {
                    self.check_for_resume();
                    // The grab loop already observed this event in the
                    // compositor. Observing it again would re-subtract an
                    // empty Damage and re-add the whole bounding rectangle.
                    event::dispatch_policy(self, evt);
                    self.poll_popup_child();
                    self.present_compositor();
                    let _ = self.conn.flush();
                    continue;
                }
                None => self.next_event()?,
            };
            self.check_for_resume();
            event::dispatch(self, evt);
            self.poll_popup_child();
            self.present_compositor();
            let _ = self.conn.flush();
        }
        Ok(())
    }

    /// Wait for an X event while still checking the popup's lifecycle during
    /// idle periods. `poll(2)` sleeps in the kernel until X11 is readable or
    /// the 250 ms cleanup deadline expires; there is no userspace busy loop.
    fn next_event(&mut self) -> Result<Event> {
        loop {
            // Drain x11rb's userspace queue before sleeping. In particular,
            // synchronous X11 replies can have buffered events even when the
            // underlying socket is no longer readable.
            if let Some(event) = self.conn.poll_for_event()? {
                return Ok(event);
            }
            let settle = [
                self.compositor
                    .as_ref()
                    .and_then(Compositor::settle_timeout),
                self.compositor_retry_timeout(),
            ]
            .into_iter()
            .flatten()
            .min();
            if self.popup_child.is_none() && settle.is_none() {
                return Ok(self.conn.wait_for_event()?);
            }
            // A resized window gets a few timed repaints; the sleep ends at
            // the earlier of that deadline and the popup cleanup interval.
            let mut wake = if self.popup_child.is_some() {
                CHILD_CLEANUP_INTERVAL
            } else {
                Timespec {
                    tv_sec: 3600,
                    tv_nsec: 0,
                }
            };
            if let Some(settle) = settle {
                let timer = Timespec {
                    tv_sec: settle.as_secs() as _,
                    tv_nsec: settle.subsec_nanos() as _,
                };
                if (timer.tv_sec, timer.tv_nsec) < (wake.tv_sec, wake.tv_nsec) {
                    wake = timer;
                }
            }
            let mut fds = [PollFd::new(self.conn.stream(), PollFlags::IN)];
            loop {
                match poll(&mut fds, Some(&wake)) {
                    Ok(_) => break,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(error) => return Err(error.into()),
                }
            }
            // A timeout is a normal wake-up: try_wait() performs waitpid(WNOHANG)
            // and reaps an exited child without blocking the X11 event loop.
            self.check_for_resume();
            self.poll_popup_child();
            self.present_compositor();
            let _ = self.conn.flush();
        }
    }

    /// Check the popup at each event-loop wake-up. During idle periods the
    /// timed X11 descriptor poll bounds detection latency to 250 ms.
    fn poll_popup_child(&mut self) {
        let Some((_, child)) = self.popup_child.as_mut() else {
            return;
        };
        let finished = match child.try_wait() {
            Ok(None) => false,
            Ok(Some(_)) => true,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                true
            }
        };
        if finished {
            self.popup_child = None;
            self.clear_active_popup();
        }
    }

    /// Transfer a launched program to the shared pidfd-driven reaper.
    ///
    /// The central worker uses one poll loop for all fire-and-forget children;
    /// it never waits for unrelated popup or synchronous helper processes.
    fn track_child(child: Child) {
        crate::children::reap(child);
    }

    /// Terminate the active built-in popup and wait for it to release its X11
    /// connection. This prevents overlapping popup children from fighting for
    /// the global keyboard/pointer grabs and also makes restart/quit reliable.
    fn stop_popup_child(&mut self) {
        if let Some((_, mut child)) = self.popup_child.take() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        self.clear_active_popup();
    }

    /// Update the popup anchor and redraw affected bars as one state change.
    /// The overline is derived from this state during bar rendering, so the
    /// indicator appears only while its associated popup is actually active.
    fn set_active_popup(&mut self, monitor_idx: usize, anchor: PopupAnchor) {
        let previous = self.active_popup.replace((monitor_idx, anchor));
        if let Some((previous_monitor, _)) = previous {
            if previous_monitor != monitor_idx {
                self.draw_bar(previous_monitor);
            }
        }
        self.draw_bar(monitor_idx);
    }

    /// Clear the active popup anchor and redraw the bar that owned the popup.
    fn clear_active_popup(&mut self) {
        if let Some((monitor_idx, _)) = self.active_popup.take() {
            self.draw_bar(monitor_idx);
        }
    }

    // ---------------------------------------------------------- EWMH state

    fn current_desktop_index(&self) -> u32 {
        let tags = self
            .monitors
            .get(self.focused_monitor)
            .map(|m| m.selected_tags)
            .unwrap_or(1);
        if tags == 0 {
            0
        } else {
            tags.trailing_zeros()
        }
    }

    pub fn update_client_list(&self) -> Result<()> {
        let windows: Vec<u32> = self.clients.iter().map(|(_, c)| c.window).collect();
        let mut stacking = Vec::new();
        for mon in &self.monitors {
            for &k in &mon.stack {
                if let Some(c) = self.clients.get(k) {
                    stacking.push(c.window);
                }
            }
        }
        self.atoms
            .set_window(&self.conn, self.root, self.atoms.net_client_list, &windows)?;
        self.atoms.set_window(
            &self.conn,
            self.root,
            self.atoms.net_client_list_stacking,
            &stacking,
        )?;
        Ok(())
    }

    /// Update `_NET_WM_DESKTOP` for a single client after its tags changed.
    ///
    /// This used to be done for every client from [`Self::update_client_list`],
    /// which is also called on focus changes: switching focus then wrote one
    /// property per window for no reason. The value is only meaningful when the
    /// tag assignment actually moves.
    pub(crate) fn update_client_desktop(&self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let desktop = if client.tags == 0 {
            0
        } else {
            client.tags.trailing_zeros()
        };
        self.atoms
            .set_u32(
                &self.conn,
                client.window,
                self.atoms.net_wm_desktop,
                &[desktop],
            )
            .ok();
    }

    pub fn update_focus(&self) -> Result<()> {
        let active = self
            .focused_client()
            .and_then(|k| self.clients.get(k))
            .map(|c| c.window)
            .unwrap_or(0);
        self.atoms.set_window(
            &self.conn,
            self.root,
            self.atoms.net_active_window,
            &[active],
        )?;
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.net_current_desktop,
            &[self.current_desktop_index()],
        )?;
        let selected: Vec<u32> = self.monitors.iter().map(|m| m.selected_tags).collect();
        self.atoms.set_u32(
            &self.conn,
            self.root,
            self.atoms.dwm_selected_tags,
            &selected,
        )?;
        let workareas: Vec<u32> = self
            .monitors
            .iter()
            .flat_map(|m| {
                [
                    m.geometry.x as u32,
                    m.geometry.y as u32,
                    m.geometry.w,
                    m.geometry.h,
                ]
            })
            .collect();
        self.atoms
            .set_u32(&self.conn, self.root, self.atoms.net_workarea, &workareas)?;
        Ok(())
    }

    // ------------------------------------------------------------- clients

    pub fn client_key(&self, window: Window) -> Option<usize> {
        self.client_index
            .get(&window)
            .copied()
            .filter(|&key| self.clients.contains(key))
    }

    pub fn focused_client(&self) -> Option<usize> {
        self.focused.filter(|&k| self.clients.contains(k))
    }

    /// Add a client at the end of the tiling order, so windows appear in the
    /// order they were opened: the clockwise layout puts the first one on
    /// the left, the second to its right, and so on. It still goes on top of the
    /// focus stack.
    pub(crate) fn attach_client(&mut self, key: usize, mon_idx: usize) {
        let Some(mon) = self.monitors.get_mut(mon_idx) else {
            return;
        };
        mon.detach(key);
        mon.clients.push(key);
        mon.stack.insert(0, key);
    }

    pub fn manage(&mut self, window: Window) -> Result<usize> {
        let attrs = self.conn.get_window_attributes(window)?.reply()?;
        if attrs.override_redirect
            || attrs.class == x11rb::protocol::xproto::WindowClass::INPUT_ONLY
            || self.client_key(window).is_some()
            || window == self.wm_check
            || self.monitors.iter().any(|m| m.bar_window == window)
            || self.systray.as_ref().is_some_and(|s| s.window == window)
            || self.systray.as_ref().is_some_and(|s| s.is_icon(window))
        {
            return Err(anyhow!("window is not manageable"));
        }

        let geom = self.conn.get_geometry(window)?.reply()?;
        let mut rect = Rect::new(
            geom.x as i32,
            geom.y as i32,
            geom.width as u32,
            geom.height as u32,
        );

        let (instance, class) = self.atoms.get_wm_class(&self.conn, window);
        let result = if cfg!(feature = "rules") {
            rules::apply(self.config.rules, &self.atoms, &self.conn, window)
        } else {
            rules::RuleResult::default()
        };

        // Transient windows inherit the tag and monitor of their parent.
        let trans = self
            .atoms
            .get_first_u32(&self.conn, window, self.atoms.wm_transient_for);
        let (mon_idx, tags) = if let Some(parent) = trans.and_then(|w| self.client_key(w)) {
            let parent = &self.clients[parent];
            (parent.monitor, parent.tags)
        } else {
            let last = self.monitors.len().saturating_sub(1);
            let default_monitor = if self.restoring {
                let (cx, cy) = (rect.x + rect.w as i32 / 2, rect.y + rect.h as i32 / 2);
                self.monitors
                    .iter()
                    .position(|m| m.full_geometry.contains(cx, cy))
                    .unwrap_or(self.focused_monitor)
            } else {
                self.focused_monitor
            };
            let mon_idx = result.monitor.unwrap_or(default_monitor).min(last);
            let rule_tags = result.tags & TAGMASK;
            // After a restart the workspace dwm recorded in `_NET_WM_DESKTOP`
            // wins over the rules, so a window moved by hand stays where it is.
            let saved_tags = if self.restoring {
                self.atoms
                    .get_first_u32(&self.conn, window, self.atoms.net_wm_desktop)
                    .filter(|&d| (d as usize) < NUM_TAGS)
                    .map(|d| 1u32 << d)
            } else {
                None
            };
            let tags = match saved_tags {
                Some(saved) => saved,
                None if rule_tags != 0 => rule_tags,
                None => self.monitors.get(mon_idx).map_or(1, |m| m.selected_tags),
            };
            (mon_idx, tags)
        };

        let window_types = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_window_type);
        let is_dock = window_types.contains(&self.atoms.net_wm_window_type_dock);
        let is_dialog = window_types.contains(&self.atoms.net_wm_window_type_dialog);

        if mon_idx < self.monitors.len() {
            let mon = &self.monitors[mon_idx];
            let area = mon.geometry;
            if rect.x + rect.w as i32 > area.x + area.w as i32 {
                rect.x = (area.x + area.w as i32 - rect.w as i32).max(area.x);
            }
            if rect.y + rect.h as i32 > area.y + area.h as i32 {
                rect.y = (area.y + area.h as i32 - rect.h as i32).max(area.y);
            }
            // A window left hidden off-screen by a crashed dwm would stay
            // unreachable; pull it back to the monitor's left edge.
            if self.restoring && rect.x + rect.w as i32 <= area.x {
                rect.x = area.x;
            }
        }

        let key = self
            .clients
            .insert(Client::new(window, mon_idx, tags, rect));
        self.client_index.insert(window, key);

        let client = &mut self.clients[key];
        client.is_floating = result.floating || trans.is_some() || is_dock || is_dialog;
        client.dismiss_on_outside_click = self
            .config
            .dismiss_classes
            .iter()
            .any(|name| *name == class || *name == instance);
        client.never_focus = is_dock;
        client.hints = read_size_hints(&self.atoms, &self.conn, window);
        client.is_fixed = client.hints.is_fixed();
        client.title = self
            .atoms
            .get_text(&self.conn, window, self.atoms.net_wm_name);
        if client.title.is_empty() {
            client.title = self.atoms.get_text(&self.conn, window, self.atoms.wm_name);
        }
        let is_fixed = client.is_fixed;
        let title_is_scratchpad = client.title == crate::config::SCRATCHPAD_TITLE;
        client.is_floating |= is_fixed;
        // The first window titled `SCRATCHPAD_TITLE` becomes the scratchpad:
        // always floating, visible on the current tagset when freshly
        // spawned and hidden after a restart until toggled. There is only
        // one; a second window with that title stays a normal client.
        if title_is_scratchpad && !self.clients.iter().any(|(_, c)| c.is_scratchpad) {
            let client = &mut self.clients[key];
            client.is_scratchpad = true;
            client.is_floating = true;
            client.tags = if self.restoring {
                0
            } else {
                self.monitors.get(mon_idx).map_or(1, |m| m.selected_tags)
            };
        }

        // The client is tracked from this point on. Later X requests report
        // errors instead of returning early, because a half-managed entry in
        // the slab (and its reverse index) would otherwise leak forever.
        if let Err(err) = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new().event_mask(
                EventMask::ENTER_WINDOW
                    | EventMask::FOCUS_CHANGE
                    | EventMask::PROPERTY_CHANGE
                    | EventMask::STRUCTURE_NOTIFY,
            ),
        ) {
            tracing::warn!("failed to select events on {window:#x}: {err}");
        }

        self.clients[key].border_width = self.config.border_px;

        // `Wm::new()` manages existing windows before starting the compositor.
        // Use the configuration rather than `compositor.is_active()` here so
        // newly managed startup/restored clients get Forget gravity before the
        // border-width request can trigger a backing-pixmap resize.
        if self.config.compositor {
            if let Err(err) = crate::compositor::forget_contents_on_resize(&self.conn, window) {
                tracing::debug!(
                    window = window,
                    error = %err,
                    "could not set Forget bit gravity while managing client"
                );
            }
            // Give every managed window a black background. The protocol
            // cannot report whether a window already has one (the
            // GetWindowAttributes reply carries the backing-store pixel,
            // not the background), so this cannot be conditional. Without
            // a background, the areas a resize exposes keep whatever
            // texels the reallocating pixmap reuses — including the old
            // border — while the compositor samples the pixmap before the
            // client repaints, which showed as border-colour lines
            // trailing inside the window during fast resizes. Clients
            // repaint exposed areas on Expose (the resize settle repaints
            // ask for exactly that), so the fill only covers the brief
            // pre-repaint window; a client that sets its own background
            // after being mapped overrides this again.
            if let Err(err) = self.conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().background_pixel(0),
            ) {
                tracing::debug!(
                    window = window,
                    error = %err,
                    "could not set background pixel while managing client"
                );
            }
        }

        if let Err(err) = self.conn.configure_window(
            window,
            &ConfigureWindowAux::new().border_width(self.config.border_px as u32),
        ) {
            tracing::warn!("failed to set border width on {window:#x}: {err}");
        }
        if let Err(err) = self.conn.change_window_attributes(
            window,
            &ChangeWindowAttributesAux::new()
                .border_pixel(opaque_border(self.config.colors.norm_border)),
        ) {
            tracing::warn!("failed to set border colour on {window:#x}: {err}");
        }
        if let Err(err) = self.grab_buttons(key, false) {
            tracing::warn!("failed to grab buttons on {window:#x}: {err}");
        }

        if mon_idx < self.monitors.len() {
            self.attach_client(key, mon_idx);
        }
        self.update_window_type(key);
        self.update_wm_hints(key);
        // `update_wm_hints` derives never_focus purely from WM_HINTS; a dock
        // that advertises input=True must still never take keyboard focus.
        if is_dock {
            if let Some(c) = self.clients.get_mut(key) {
                c.never_focus = true;
            }
        }
        self.update_client_desktop(key);

        if mon_idx < self.monitors.len() {
            let area = self.monitors[mon_idx].geometry;
            let client = &mut self.clients[key];
            if client.is_floating && !client.is_fullscreen && !self.restoring {
                client.geom.x = (area.x + (area.w as i32 - client.geom.w as i32) / 2).max(area.x);
                client.geom.y = (area.y + (area.h as i32 - client.geom.h as i32) / 2).max(area.y);
                self.conn
                    .configure_window(
                        window,
                        &ConfigureWindowAux::new().x(client.geom.x).y(client.geom.y),
                    )
                    .ok();
            }
        }

        // Tiling will overwrite `geom`; keep the mapped size for floating mode.
        self.clients[key].remember_floating_geom();

        match self.conn.map_window(window) {
            Ok(_) => self.clients[key].is_mapped = true,
            Err(err) => tracing::warn!("failed to map {window:#x}: {err}"),
        }
        self.atoms
            .set_u32_as(
                &self.conn,
                window,
                self.atoms.wm_state,
                self.atoms.wm_state,
                &[1, 0],
            )
            .ok();

        self.arrange(mon_idx);
        self.focus(key);
        self.sync_popup_grab();
        let _ = self.update_client_list();
        Ok(key)
    }

    pub fn unmanage(&mut self, window: Window) {
        let Some(key) = self.client_key(window) else {
            return;
        };
        // Must be computed before the slab entry goes away, otherwise focus
        // stays on a dead window after every close.
        let was_focused = self.focused == Some(key);
        self.client_index.remove(&window);
        let client = self.clients.remove(key);
        let mon_idx = client.monitor;
        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.detach(key);
        }
        if was_focused {
            self.focused = None;
        }
        self.arrange(mon_idx);
        if was_focused {
            self.focus_visible();
        }
        self.sync_popup_grab();
        let _ = self.update_client_list();
        let _ = self.update_focus();
    }

    /// Replace a client's `_NET_WM_STATE` with the given ATOM list, using the
    /// correct property type. Upstream keeps this list to one state at a time
    /// (`_NET_WM_STATE_FULLSCREEN` or `_NET_WM_STATE_DEMANDS_ATTENTION`).
    fn write_net_wm_state(&self, window: Window, states: &[u32]) {
        if states.is_empty() {
            self.atoms
                .delete(&self.conn, window, self.atoms.net_wm_state)
                .ok();
        } else {
            self.atoms
                .set_atom(&self.conn, window, self.atoms.net_wm_state, states)
                .ok();
        }
    }

    /// Port of upstream `updatewindowtype()`: fullscreen and dialog hints are
    /// applied when a client is managed or changes `_NET_WM_WINDOW_TYPE`.
    pub(crate) fn update_window_type(&mut self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let (window, fullscreen) = (client.window, client.is_fullscreen);
        let is_fullscreen_hint = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_state)
            .contains(&self.atoms.net_wm_state_fullscreen);
        if is_fullscreen_hint && !fullscreen {
            self.set_fullscreen(key, true);
        }
        let is_dialog = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.net_wm_window_type)
            .contains(&self.atoms.net_wm_window_type_dialog);
        if is_dialog {
            if let Some(client) = self.clients.get_mut(key) {
                client.is_floating = true;
            }
        }
    }

    /// Port of upstream `updatewmhints()`: urgency and keyboard-input hints.
    pub(crate) fn update_wm_hints(&mut self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let window = client.window;
        let is_focused = self.focused_client() == Some(key);
        let mut values = self.atoms.get_u32(&self.conn, window, self.atoms.wm_hints);
        if values.is_empty() {
            return;
        }
        const INPUT_HINT: u32 = 1 << 0;
        const URGENCY_HINT: u32 = 1 << 8;
        let flags = values[0];
        let urgent = flags & URGENCY_HINT != 0;
        let mut clear_focused_urgency = false;
        if is_focused && urgent {
            // Upstream clears the hint in the property but leaves the
            // in-memory urgency bit alone for the selected client.
            values[0] &= !URGENCY_HINT;
            clear_focused_urgency = true;
        }
        let never_focus = flags & INPUT_HINT != 0 && values.get(1).copied().unwrap_or(0) == 0;
        if let Some(client) = self.clients.get_mut(key) {
            client.never_focus = never_focus;
            if !is_focused {
                client.is_urgent = urgent;
            }
        }
        if clear_focused_urgency {
            self.atoms
                .set_u32_as(
                    &self.conn,
                    window,
                    self.atoms.wm_hints,
                    self.atoms.wm_hints,
                    &values,
                )
                .ok();
        }
    }

    /// Port of upstream `seturgent()`: urgency lives in `WM_HINTS`, not in
    /// `_NET_WM_STATE`. The latter is reserved for the fullscreen property this
    /// fork replaces wholesale.
    pub fn set_urgent(&mut self, key: usize, urgent: bool) {
        let Some(client) = self.clients.get_mut(key) else {
            return;
        };
        if client.is_urgent == urgent {
            return;
        }
        client.is_urgent = urgent;
        let (window, mon) = (client.window, client.monitor);
        const URGENCY_HINT: u32 = 1 << 8;
        let mut values = self.atoms.get_u32(&self.conn, window, self.atoms.wm_hints);
        if values.is_empty() {
            values.resize(9, 0);
        }
        if urgent {
            values[0] |= URGENCY_HINT;
        } else {
            values[0] &= !URGENCY_HINT;
        }
        self.atoms
            .set_u32_as(
                &self.conn,
                window,
                self.atoms.wm_hints,
                self.atoms.wm_hints,
                &values,
            )
            .ok();
        self.draw_bar(mon);
    }

    // --------------------------------------------------------------- focus

    /// Port of upstream `focus()`. A hidden client falls back to the first
    /// visible one on its monitor; `never_focus` clients are still selected,
    /// raised and recorded in `_NET_ACTIVE_WINDOW`, but never take X input.
    pub fn focus(&mut self, key: usize) {
        let mut key = key;
        let Some(mon_idx) = self.clients.get(key).map(|c| c.monitor) else {
            return;
        };
        let selected = self.monitors.get(mon_idx).map_or(0, |m| m.selected_tags);
        if !self
            .clients
            .get(key)
            .is_some_and(|c| c.is_visible_on(selected))
        {
            let Some(visible) = self.monitors.get(mon_idx).and_then(|m| {
                m.stack.iter().copied().find(|&k| {
                    self.clients
                        .get(k)
                        .is_some_and(|c| c.is_visible_on(selected))
                })
            }) else {
                return;
            };
            key = visible;
        }

        // The previous focus is explicit, not inferred from the stack. During
        // `scan()` and tag switches the stack has already changed before this
        // call; deriving it from the stack left visible clients without their
        // click-to-focus grab.
        let previous_key = self
            .focused
            .filter(|&k| k != key && self.clients.contains(k));
        let previous = previous_key.and_then(|k| self.clients.get(k).map(|c| c.window));
        let (window, never_focus, was_urgent) = match self.clients.get(key) {
            Some(c) => (c.window, c.never_focus, c.is_urgent),
            None => return,
        };

        if let Some(old_win) = previous {
            self.conn
                .change_window_attributes(
                    old_win,
                    &ChangeWindowAttributesAux::new()
                        .border_pixel(opaque_border(self.config.colors.norm_border)),
                )
                .ok();
            // A border colour change sends no Damage event.
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.mark_window_dirty(old_win);
            }
        }
        if let Some(pk) = previous_key {
            // Upstream `unfocus()`: the old client goes back to click-to-focus.
            self.grab_buttons(pk, false).ok();
        }

        self.focused_monitor = mon_idx;
        if let Some(mon) = self.monitors.get_mut(mon_idx) {
            mon.raise(key);
        }
        if !never_focus {
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)
                .ok();
        }
        self.conn
            .change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new()
                    .border_pixel(opaque_border(self.config.colors.sel_border)),
            )
            .ok();
        if let Some(compositor) = self.compositor.as_mut() {
            compositor.mark_window_dirty(window);
        }
        self.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .ok();
        self.grab_buttons(key, true).ok();
        self.focused = Some(key);

        // Upstream's `setfocus()` always sends WM_TAKE_FOCUS, even to clients
        // that declined keyboard input.
        let event = crate::systray::client_message_bytes(
            window,
            self.atoms.wm_protocols,
            [self.atoms.wm_take_focus, x11rb::CURRENT_TIME, 0, 0, 0],
        );
        self.conn
            .send_event(false, window, EventMask::NO_EVENT, event)
            .ok();

        if was_urgent {
            self.set_urgent(key, false);
        }
        let _ = self.update_focus();
        let _ = self.update_client_list();
        self.draw_all_bars();
    }

    /// Upstream `focusstack()`: walk `m->clients` (tiling order), not the
    /// focus stack, and skip hidden clients.
    /// Focus the nearest visible window in a cardinal direction from the
    /// currently focused one, by window centre (`Alt`+arrows). No-op at
    /// the edge or without a focused window.
    pub fn focus_direction(&mut self, dir: Direction) {
        let Some(cur_key) = self.focused_client() else {
            return;
        };
        let Some(cur) = self.clients.get(cur_key) else {
            return;
        };
        let mon_idx = cur.monitor;
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let cur_centre = doubled_centre(cur);
        let mut best: Option<(i64, usize)> = None;
        for &key in &mon.clients {
            if key == cur_key {
                continue;
            }
            let Some(cand) = self.clients.get(key) else {
                continue;
            };
            if !cand.is_visible_on(selected) {
                continue;
            }
            let Some(score) = directional_score(cur_centre, doubled_centre(cand), dir) else {
                continue;
            };
            if best.is_none_or(|(best_score, _)| score < best_score) {
                best = Some((score, key));
            }
        }
        if let Some((_, key)) = best {
            self.focus(key);
        }
    }

    /// View the next/previous workspace cyclically (`Alt+Tab` /
    /// `Alt+Shift+Tab`). Empty workspaces are included, so every press
    /// advances by exactly one tag.
    pub fn cycle_workspace(&mut self, dir: i32) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let count = NUM_TAGS as i32;
        if count <= 1 || dir == 0 {
            return;
        }
        if mon.selected_tags == 0 {
            self.view(1);
            return;
        }
        let cur = mon.selected_tags.trailing_zeros() as i32;
        let next = (cur + dir.signum()).rem_euclid(count);
        self.view(1u32 << next as u32);
    }

    pub fn focus_stack(&mut self, dir: i32) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let selected = mon.selected_tags;
        if self
            .focused_client()
            .is_some_and(|k| self.clients.get(k).is_some_and(|c| c.is_fullscreen))
            && self.config.lock_fullscreen
        {
            return;
        }
        let order = mon.clients.clone();
        if order.is_empty() {
            return;
        }
        let pos = self
            .focused_client()
            .and_then(|k| order.iter().position(|&s| s == k))
            .unwrap_or(0);
        let visible = |k: usize| {
            self.clients
                .get(k)
                .is_some_and(|c| c.is_visible_on(selected))
        };
        let mut target = None;
        if dir > 0 {
            target = order.iter().skip(pos + 1).copied().find(|&k| visible(k));
            if target.is_none() {
                target = order.iter().copied().find(|&k| visible(k));
            }
        } else {
            // Last visible client before the selection; if none, the last
            // visible client at or after it (upstream wraps this way).
            for &k in order.iter().take(pos) {
                if visible(k) {
                    target = Some(k);
                }
            }
            if target.is_none() {
                for &k in order.iter().skip(pos) {
                    if visible(k) {
                        target = Some(k);
                    }
                }
            }
        }
        if let Some(k) = target {
            self.focus(k);
        }
    }

    pub fn focus_visible(&mut self) {
        let idx = self.focused_monitor;
        let Some(mon) = self.monitors.get(idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let next = mon.stack.iter().copied().find(|&k| {
            self.clients
                .get(k)
                .is_some_and(|c| c.is_visible_on(selected))
        });
        if let Some(k) = next {
            self.focus(k);
        } else {
            // Upstream `focus(NULL)` deletes the active-window property and
            // restores the click grab on the client that just lost focus.
            if let Some(k) = self.focused.take().filter(|&k| self.clients.contains(k)) {
                let window = self.clients.get(k).map(|c| c.window);
                if let Some(window) = window {
                    self.conn
                        .change_window_attributes(
                            window,
                            &ChangeWindowAttributesAux::new()
                                .border_pixel(opaque_border(self.config.colors.norm_border)),
                        )
                        .ok();
                    if let Some(compositor) = self.compositor.as_mut() {
                        compositor.mark_window_dirty(window);
                    }
                }
                self.grab_buttons(k, false).ok();
            }
            self.conn
                .set_input_focus(InputFocus::POINTER_ROOT, self.root, x11rb::CURRENT_TIME)
                .ok();
            self.atoms
                .delete(&self.conn, self.root, self.atoms.net_active_window)
                .ok();
            let _ = self.update_focus();
            self.draw_all_bars();
        }
    }

    pub fn focus_mon(&mut self, dir: i32) {
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        self.focused_monitor = (self.focused_monitor as i32 + dir).rem_euclid(n) as usize;
        self.focus_visible();
        self.draw_all_bars();
        let _ = self.update_focus();
    }

    pub fn tag_mon(&mut self, dir: i32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        if self.monitors.len() < 2 {
            return;
        }
        let n = self.monitors.len() as i32;
        let old = self.clients[key].monitor;
        let new = (old as i32 + dir).rem_euclid(n) as usize;
        self.monitors[old].detach(key);
        self.clients[key].monitor = new;
        // Upstream `sendmon()` adopts the destination monitor's active tags.
        self.clients[key].tags = self.monitors[new].selected_tags;
        self.attach_client(key, new);
        self.update_client_desktop(key);
        self.focused_monitor = new;
        self.arrange(old);
        self.arrange(new);
        self.focus_visible();
    }

    // ---------------------------------------------------------------- tags

    /// Upstream `view()`: switch the active tag slot, writing a new tag set
    /// only when the requested mask is non-zero.
    pub fn view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mask = mask & TAGMASK;
        let old = self.monitors[idx].selected_tags;
        if mask == old {
            return;
        }
        // The calendar/network popups belong to the workspace they were opened
        // on; leaving it must not carry them along.
        self.close_popups();
        let mon = &mut self.monitors[idx];
        mon.selected_tagset ^= 1;
        std::mem::swap(&mut mon.selected_tags, &mut mon.previous_tags);
        if mask != 0 {
            mon.selected_tags = mask;
            mon.previous_tags = old;
        }
        self.apply_tag_settings(idx);
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    /// Load the layout, master count/size and bar visibility of the workspace
    /// that just became active, so every workspace behaves individually.
    fn apply_tag_settings(&mut self, idx: usize) {
        let bar_changed = self.monitors[idx].switch_tag_settings();
        // Work area depends on the restored bar state even when visibility did
        // not change, but bar/tray X work only matters when it actually did.
        let bar_height = self.bar.height;
        self.monitors[idx].sync_geometry(bar_height, self.config.top_bar);
        if !bar_changed {
            return;
        }
        self.place_bar_windows().ok();
        self.refresh_systray().ok();
    }

    /// Upstream `toggleview()`: mutate only the active slot; a zero result is
    /// ignored so the user can never land on an empty tag set.
    pub fn toggle_view(&mut self, mask: u32) {
        let idx = self.focused_monitor;
        let mask = mask & TAGMASK;
        if mask == 0 {
            return;
        }
        let mon = &mut self.monitors[idx];
        let new = mon.selected_tags ^ mask;
        if new == 0 {
            return;
        }
        mon.selected_tags = new;
        self.close_popups();
        self.apply_tag_settings(idx);
        self.focus_visible();
        self.arrange(idx);
        self.draw_all_bars();
    }

    pub fn tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        // Upstream ignores an empty tag mask; applying it would hide the
        // client on every tag with no way to bring it back.
        if mask & TAGMASK == 0 {
            return;
        }
        self.clients[key].tags = mask & TAGMASK;
        self.close_popups();
        let mon = self.clients[key].monitor;
        self.update_client_desktop(key);
        self.focus_visible();
        self.arrange(mon);
    }

    pub fn toggle_tag(&mut self, mask: u32) {
        let Some(key) = self.focused_client() else {
            return;
        };
        // Upstream `toggletag()` ignores a result of 0: an untagged client is
        // invisible on every tag with no way to bring it back.
        let new = self.clients[key].tags ^ (mask & TAGMASK);
        if new == 0 {
            return;
        }
        self.clients[key].tags = new;
        self.close_popups();
        let mon = self.clients[key].monitor;
        self.update_client_desktop(key);
        self.focus_visible();
        self.arrange(mon);
    }

    // ------------------------------------------------------------- layouts

    pub fn set_layout(&mut self, index: usize) {
        let Some(kind) = self.config.layouts.get(index).copied() else {
            return;
        };
        let idx = self.focused_monitor;
        self.monitors[idx].set_layout_kind(kind);
        self.arrange(idx);
    }

    pub fn next_layout(&mut self) {
        let idx = self.focused_monitor;
        let current = self.monitors[idx].layout();
        let next = next_layout_kind(self.config.layouts, current);
        self.monitors[idx].set_layout_kind(next);
        self.arrange(idx);
    }

    /// `Mod+g`: tiling with gaps on and off.
    pub fn toggle_gaps(&mut self) {
        let idx = self.focused_monitor;
        let current = self.monitors[idx].layout();
        let next = toggle_gap_layout(self.config.layouts, current);
        if next != current {
            self.monitors[idx].set_layout_kind(next);
            self.arrange(idx);
        }
    }

    pub fn inc_nmaster(&mut self, delta: i32) {
        let idx = self.focused_monitor;
        let count = self.monitors[idx].master_count as i32 + delta;
        self.monitors[idx].master_count = count.clamp(0, 100) as usize;
        self.arrange(idx);
    }

    pub fn set_mfact(&mut self, delta: f32) {
        let idx = self.focused_monitor;
        let factor = (self.monitors[idx].master_factor + delta).clamp(0.05, 0.95);
        self.monitors[idx].master_factor = factor;
        self.arrange(idx);
    }

    pub fn zoom(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let idx = self.focused_monitor;
        let selected = self.monitors[idx].selected_tags;
        let layout = self.monitors[idx].layout();
        if self.clients[key].is_floating || layout == LayoutKind::Floating {
            return;
        }
        let tiled: Vec<usize> = self.monitors[idx]
            .clients
            .iter()
            .copied()
            .filter(|&k| {
                self.clients
                    .get(k)
                    .is_some_and(|c| !c.is_floating && c.is_visible_on(selected))
            })
            .collect();
        if tiled.first() == Some(&key) && tiled.len() == 1 {
            return;
        }
        // Upstream `pop()`: move the focused client to the head of the
        // tiling order, making it the master window.
        let mon = &mut self.monitors[idx];
        mon.clients.retain(|&k| k != key);
        mon.clients.insert(0, key);
        self.arrange(idx);
    }

    /// Re-arm Forget bit gravity immediately before a WM-owned size/border
    /// change. Some toolkits change bit-gravity after the window is managed;
    /// setting it only in `manage()` is therefore not sufficient to prevent
    /// the X server from retaining stale pixels during a later resize.
    pub(crate) fn prepare_client_resize(&self, window: Window) {
        if !self.config.compositor {
            return;
        }
        if let Err(error) = crate::compositor::queue_forget_contents_on_resize(&self.conn, window) {
            tracing::debug!(
                window = window,
                error = %error,
                "could not queue Forget bit gravity before client resize"
            );
        }
    }

    /// Show or hide the scratchpad terminal, spawning it on first use.
    /// Visibility is plain tag membership: hidden means `tags == 0`, which
    /// `show_hide` parks off-screen like a window on another tag, and shown
    /// means the focused monitor's current tagset, focused. A scratchpad
    /// living on another monitor moves here, like `tag_mon` moves a client.
    pub fn toggle_scratchpad(&mut self) {
        let mon_idx = self.focused_monitor;
        let Some(key) = self
            .clients
            .iter()
            .find_map(|(k, c)| c.is_scratchpad.then_some(k))
        else {
            self.spawn(self.config.scratchpad_cmd);
            return;
        };
        let sc_mon = self.clients[key].monitor;
        let visible = self.clients[key].is_visible_on(self.monitors[sc_mon].selected_tags);
        if visible {
            self.clients[key].tags = 0;
            self.update_client_desktop(key);
            self.arrange(sc_mon);
            if sc_mon == mon_idx {
                self.focus_visible();
            }
            return;
        }
        if sc_mon != mon_idx {
            self.monitors[sc_mon].detach(key);
            self.clients[key].monitor = mon_idx;
            self.attach_client(key, mon_idx);
            self.arrange(sc_mon);
        }
        self.clients[key].tags = self.monitors[mon_idx].selected_tags;
        self.clients[key].is_floating = true;
        self.update_client_desktop(key);
        self.arrange(mon_idx);
        self.focus(key);
    }

    pub fn toggle_floating(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let Some(client) = self.clients.get(key) else {
            return;
        };
        if client.is_fullscreen {
            return;
        }

        let mon_idx = client.monitor;
        let is_fixed = client.is_fixed;
        let will_float = !client.is_floating || is_fixed;
        let floating_geom = client.floating_geom;
        let old_geom = client.geom;
        let window = client.window;
        let bw = client.border_width;

        if will_float {
            let Some(area) = self.monitors.get(mon_idx).map(|m| m.geometry) else {
                return;
            };
            // Restore the size from before tiling instead of floating the
            // tiled rectangle, then centre that original window.
            let mut geom = floating_geom;
            geom.w = geom.w.max(1);
            geom.h = geom.h.max(1);
            geom.x = (area.x + (area.w as i32 - geom.w as i32) / 2).max(area.x);
            geom.y = (area.y + (area.h as i32 - geom.h as i32) / 2).max(area.y);

            if client_geometry_requires_forget(old_geom, bw, geom, bw) {
                self.prepare_client_resize(window);
            }
            if let Some(client) = self.clients.get_mut(key) {
                client.is_floating = true;
                client.geom = geom;
                client.remember_floating_geom();
            }
            // `arrange` skips floating clients, so push the restored geometry
            // to the X window here (upstream calls `resize()`).
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(geom.x)
                        .y(geom.y)
                        .width(geom.w)
                        .height(geom.h)
                        .border_width(bw as u32),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, bw, geom, bw);
            self.send_configure_notify(key);
        } else if let Some(client) = self.clients.get_mut(key) {
            client.is_floating = false;
        }
        self.arrange(mon_idx);
    }

    /// Port of upstream `setfullscreen()`. Entering fullscreen saves the
    /// floating/border state and resizes and raises the client; leaving it
    /// restores that state and rearranges the monitor.
    pub fn set_fullscreen(&mut self, key: usize, enabled: bool) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        if client.is_fullscreen == enabled {
            return;
        }
        let (window, mon_idx) = (client.window, client.monitor);
        // Fullscreen covers the whole output, including the bar area.
        let Some(area) = self.monitors.get(mon_idx).map(|m| m.full_geometry) else {
            return;
        };
        let old = (client.geom, client.is_floating, client.border_width);
        if enabled {
            if client_geometry_requires_forget(old.0, old.2, area, 0) {
                self.prepare_client_resize(window);
            }
            self.write_net_wm_state(window, &[self.atoms.net_wm_state_fullscreen]);
            {
                let client = &mut self.clients[key];
                client.is_fullscreen = true;
                client.restore_geom = Some(old.0);
                client.restore_floating = old.1;
                client.restore_border = old.2;
                client.is_floating = true;
                client.border_width = 0;
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(area.x)
                        .y(area.y)
                        .width(area.w)
                        .height(area.h)
                        .border_width(0)
                        .stack_mode(StackMode::ABOVE),
                )
                .ok();
            self.sync_compositor_geometry(window, old.0, old.2, area, 0);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = area;
            }
            return;
        }
        self.write_net_wm_state(window, &[]);
        let restore = self.clients[key].restore_geom.take().unwrap_or(old.0);
        let floating = self.clients[key].restore_floating;
        let border = self.clients[key].restore_border;
        if client_geometry_requires_forget(old.0, old.2, restore, border) {
            self.prepare_client_resize(window);
        }
        {
            let client = &mut self.clients[key];
            client.is_fullscreen = false;
            client.is_floating = floating;
            client.border_width = border;
            client.restore_border = border;
            client.geom = restore;
        }
        self.conn
            .configure_window(
                window,
                &ConfigureWindowAux::new()
                    .x(restore.x)
                    .y(restore.y)
                    .width(restore.w)
                    .height(restore.h)
                    .border_width(border as u32),
            )
            .ok();
        self.sync_compositor_geometry(window, old.0, old.2, restore, border);
        self.arrange(mon_idx);
    }

    pub fn toggle_fullscreen(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let enabled = self.clients[key].is_fullscreen;
        self.set_fullscreen(key, !enabled);
    }

    // -------------------------------------------------------------- layout

    /// Update the compositor's cached geometry alongside a WM-owned
    /// `ConfigureWindow`.
    ///
    /// The server's `ConfigureNotify` only reaches the compositor on a later
    /// event-loop iteration, but a frame is presented before then. Without
    /// this the frame shown right after a layout change can still contain the
    /// previous border seam: the surviving window paints only its old extent,
    /// leaving the neighbour's old border line inside the area it now covers.
    /// Keeping the cache in step makes that first frame correct, exactly as
    /// the interactive move/resize paths already do.
    fn sync_compositor_geometry(
        &mut self,
        window: Window,
        old: Rect,
        old_border: u16,
        new: Rect,
        new_border: u16,
    ) {
        let Some(compositor) = self.compositor.as_mut() else {
            return;
        };
        if old.x != new.x || old.y != new.y {
            compositor.move_window(window, new.x, new.y);
        }
        if old.w != new.w || old.h != new.h || old_border != new_border {
            compositor.resize_window(
                &self.conn,
                window,
                new.w.min(u32::from(u16::MAX)) as u16,
                new.h.min(u32::from(u16::MAX)) as u16,
                new_border,
            );
        }
    }

    pub fn arrange(&mut self, mon_idx: usize) {
        if self.monitors.get(mon_idx).is_none() {
            return;
        }
        let border_px = self.config.border_px;
        let ctx = layout::LayoutContext {
            monitor: &self.monitors[mon_idx],
            clients: &self.clients,
            border_px,
        };
        let rects = layout::arrange(&ctx);
        for (key, rect) in rects {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            let (window, old_geom, old_border) = (client.window, client.geom, client.border_width);
            if old_geom == rect && old_border == border_px {
                continue;
            }
            let size_or_border_changed =
                client_geometry_requires_forget(old_geom, old_border, rect, border_px);
            if size_or_border_changed {
                self.prepare_client_resize(window);
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(rect.x)
                        .y(rect.y)
                        .width(rect.w)
                        .height(rect.h)
                        .border_width(border_px as u32),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, old_border, rect, border_px);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = rect;
                client.border_width = border_px;
            }
        }

        // Fullscreen clients override any layout geometry, covering the bar.
        let fullscreens: Vec<usize> = self.monitors[mon_idx]
            .stack
            .iter()
            .copied()
            .filter(|&k| {
                self.clients
                    .get(k)
                    .is_some_and(|c| c.is_fullscreen && c.monitor == mon_idx)
            })
            .collect();
        let area = self.monitors[mon_idx].full_geometry;
        for key in fullscreens {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            let (window, old_geom, old_border) = (client.window, client.geom, client.border_width);
            if old_geom == area && old_border == 0 {
                continue;
            }
            if client_geometry_requires_forget(old_geom, old_border, area, 0) {
                self.prepare_client_resize(window);
            }
            self.conn
                .configure_window(
                    window,
                    &ConfigureWindowAux::new()
                        .x(area.x)
                        .y(area.y)
                        .width(area.w)
                        .height(area.h)
                        .border_width(0),
                )
                .ok();
            self.sync_compositor_geometry(window, old_geom, old_border, area, 0);
            if let Some(client) = self.clients.get_mut(key) {
                client.geom = area;
                client.border_width = 0;
            }
        }

        self.show_hide(mon_idx);
        self.restack(mon_idx);
        self.draw_bar(mon_idx);
    }

    /// Port of upstream `restack()`: keep tiled clients below the bar in focus
    /// order, and raise a floating selection above everything else.
    pub(crate) fn restack(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let layout = mon.layout();
        let selected_tags = mon.selected_tags;
        let bar_window = mon.bar_window;
        let showbar = mon.showbar;
        let has_arrange = layout.has_arrange();
        let focused = self.focused_client().filter(|&key| {
            self.clients
                .get(key)
                .is_some_and(|c| c.monitor == mon_idx && c.is_visible_on(selected_tags))
        });
        let raised = focused
            .filter(|&key| !has_arrange || self.clients.get(key).is_some_and(|c| c.is_floating));
        let tiled: Vec<usize> = if has_arrange {
            mon.stack
                .iter()
                .copied()
                .filter(|&key| {
                    self.clients.get(key).is_some_and(|c| {
                        !c.is_floating && c.is_visible_on(selected_tags) && !c.is_fullscreen
                    })
                })
                .collect()
        } else {
            Vec::new()
        };
        let signature = (has_arrange, raised, tiled.clone(), bar_window, showbar);
        if self.monitors[mon_idx].restack_applied.as_ref() == Some(&signature) {
            return;
        }
        if let Some(key) = raised {
            self.conn
                .configure_window(
                    self.clients[key].window,
                    &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                )
                .ok();
        }
        if !has_arrange {
            self.monitors[mon_idx].restack_applied = Some(signature);
            return;
        }
        let mut sibling = bar_window;
        for &key in &tiled {
            self.conn
                .configure_window(
                    self.clients[key].window,
                    &ConfigureWindowAux::new()
                        .sibling(sibling)
                        .stack_mode(StackMode::BELOW),
                )
                .ok();
            sibling = self.clients[key].window;
        }
        self.monitors[mon_idx].restack_applied = Some(signature);
    }

    /// Send the synthetic `ConfigureNotify` upstream uses to tell a tiled or
    /// border-changed client about the geometry dwm assigned it.
    pub(crate) fn send_configure_notify(&self, key: usize) {
        let Some(client) = self.clients.get(key) else {
            return;
        };
        let event = ConfigureNotifyEvent {
            response_type: 22,
            sequence: 0,
            event: client.window,
            window: client.window,
            above_sibling: 0,
            x: client.geom.x as i16,
            y: client.geom.y as i16,
            width: client.geom.w as u16,
            height: client.geom.h as u16,
            border_width: client.border_width,
            override_redirect: false,
        };
        self.conn
            .send_event(false, client.window, EventMask::STRUCTURE_NOTIFY, event)
            .ok();
    }

    /// Upstream's `showhide()` moves hidden clients off-screen instead of
    /// unmapping them, so tag switches do not generate UnmapNotify events.
    fn show_hide(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        let selected = mon.selected_tags;
        let keys: Vec<usize> = mon.stack.to_vec();
        for &key in &keys {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            if client.is_visible_on(selected) {
                let (window, was_offscreen, was_mapped) =
                    (client.window, client.offscreen, client.is_mapped);
                if !was_mapped {
                    self.conn.map_window(window).ok();
                    self.clients[key].is_mapped = true;
                }
                if was_offscreen {
                    let geom = self.clients[key].geom;
                    self.conn
                        .configure_window(window, &ConfigureWindowAux::new().x(geom.x).y(geom.y))
                        .ok();
                    self.clients[key].offscreen = false;
                }
                if was_offscreen || !was_mapped {
                    self.atoms
                        .delete(&self.conn, window, self.atoms.net_wm_state_hidden)
                        .ok();
                }
            } else if let Some(client) = self.clients.get(key) {
                if !client.offscreen {
                    let (window, geom) = (client.window, client.geom);
                    // Include the border and clamp to >= 1: `-2 * 0 == 0` left
                    // "hidden" zero-width windows visible at the origin.
                    let hide_x = -2 * (geom.w as i32 + 2 * client.border_width as i32).max(1);
                    self.conn
                        .configure_window(window, &ConfigureWindowAux::new().x(hide_x).y(geom.y))
                        .ok();
                    self.clients[key].offscreen = true;
                }
            }
        }
        // A popup moved off-screen by a tag change must not keep the root
        // click grab that would otherwise swallow every client ButtonPress.
        self.sync_popup_grab();
    }

    /// Tag masks holding at least one client / an urgent client on a monitor.
    pub(crate) fn occupied_and_urgent_tags(&self, mon_idx: usize) -> (u32, u32) {
        let mut occupied = 0u32;
        let mut urgent = 0u32;
        if let Some(mon) = self.monitors.get(mon_idx) {
            for &k in &mon.clients {
                if let Some(c) = self.clients.get(k) {
                    occupied |= c.tags;
                    if c.is_urgent {
                        urgent |= c.tags;
                    }
                }
            }
        }
        (occupied, urgent)
    }

    pub(crate) fn occupied_tags(&self, mon_idx: usize) -> u32 {
        self.occupied_and_urgent_tags(mon_idx).0
    }

    /// Whether tag `mask` gets a box in the bar: always when vacant tags are
    /// shown, otherwise only when occupied or selected. Drawing, click
    /// hit-testing and the centre-group prefix width must all agree on this.
    pub(crate) fn tag_is_drawn(&self, mon_idx: usize, mask: u32, occupied: u32) -> bool {
        !self.hide_vacant_tags
            || occupied & mask != 0
            || self
                .monitors
                .get(mon_idx)
                .is_some_and(|m| m.selected_tags & mask != 0)
    }

    pub fn draw_bar(&mut self, mon_idx: usize) {
        let Some(mon) = self.monitors.get(mon_idx) else {
            return;
        };
        if !mon.showbar {
            return;
        }
        let (occupied, urgent) = self.occupied_and_urgent_tags(mon_idx);
        let systray_width = self.systray_width_for(mon_idx);
        let status_width = self.status_width(mon_idx);
        let is_selected = mon_idx == self.focused_monitor;
        let focused_tags = if is_selected {
            self.focused_client()
                .and_then(|k| self.clients.get(k))
                .filter(|c| c.monitor == mon_idx && c.is_visible_on(mon.selected_tags))
                .map_or(0, |c| c.tags)
        } else {
            0
        };
        let network_span = self.network_span(mon_idx);
        let active_popup = self
            .active_popup
            .filter(|(idx, _)| *idx == mon_idx)
            .map(|(_, anchor)| anchor);
        let conn = &self.conn;
        let atoms = &self.atoms;
        let bar = &self.bar;
        let config = self.config;
        let mon = &self.monitors[mon_idx];
        let _ = bar.draw(
            conn,
            atoms,
            mon,
            config,
            occupied,
            urgent,
            self.hide_vacant_tags,
            self.urgent_blink,
            focused_tags,
            systray_width,
            status_width,
            &self.system_modules,
            is_selected,
            &self.clock_text,
            &self.network_text,
            network_span,
            active_popup,
        );
        // Do not raise the bar here: restacking it on every redraw generates
        // events that trigger another redraw. The bar is stacked once when it
        // is created and kept below floating windows by `restack()`.
        //
        // The upload was queued on this connection, so rendering now is
        // ordered after it and shows the new bar without waiting for Damage.
        if let Some(bar_window) = self.monitors.get(mon_idx).map(|mon| mon.bar_window) {
            if let Some(compositor) = self.compositor.as_mut() {
                compositor.mark_window_dirty(bar_window);
            }
        }
    }

    pub fn draw_all_bars(&mut self) {
        let count = self.monitors.len();
        for i in 0..count {
            self.draw_bar(i);
        }
    }

    pub fn toggle_vacant_tags(&mut self) {
        self.hide_vacant_tags = !self.hide_vacant_tags;
        self.draw_all_bars();
    }

    pub fn toggle_bar(&mut self) {
        let idx = self.focused_monitor;
        let bar_height = self.bar.height;
        let Some(mon) = self.monitors.get_mut(idx) else {
            return;
        };
        // Upstream toggles only `selmon`.
        mon.showbar = !mon.showbar;
        mon.sync_geometry(bar_height, self.config.top_bar);
        self.place_bar_windows().ok();
        self.arrange(idx);
        self.refresh_systray().ok();
        self.draw_bar(idx);
    }

    // ------------------------------------------------------------ lifecycle

    /// Ask `window` to close with `WM_DELETE_WINDOW`. Returns `false`, having
    /// sent nothing, when the client does not support the protocol.
    fn request_close(&self, window: Window) -> bool {
        let supports_delete = self
            .atoms
            .get_u32(&self.conn, window, self.atoms.wm_protocols)
            .contains(&self.atoms.wm_delete_window);
        if supports_delete {
            let event = crate::systray::client_message_bytes(
                window,
                self.atoms.wm_protocols,
                [self.atoms.wm_delete_window, x11rb::CURRENT_TIME, 0, 0, 0],
            );
            self.conn
                .send_event(false, window, EventMask::NO_EVENT, event)
                .ok();
            self.conn.flush().ok();
        }
        supports_delete
    }

    pub fn kill_client(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let window = self.clients[key].window;
        if !self.request_close(window) {
            self.conn.kill_client(window).ok();
        }
    }

    // -------------------------------------------------------------- popups

    pub fn popup_grab_active(&self) -> bool {
        self.popup_grab
    }

    /// Install or remove the root click grab depending on whether a dismissible
    /// popup is currently mapped. The grab is synchronous: every click is
    /// frozen until the handler has replayed it to the application below, so
    /// ordinary clicks still work while a popup is open.
    pub(crate) fn sync_popup_grab(&mut self) {
        let wanted = self.clients.iter().any(|(_, c)| {
            c.dismiss_on_outside_click
                && c.is_mapped
                && self
                    .monitors
                    .get(c.monitor)
                    .is_some_and(|m| c.is_visible_on(m.selected_tags))
        });
        if wanted == self.popup_grab {
            return;
        }
        if wanted {
            self.popup_grab = self
                .conn
                .grab_button(
                    false,
                    self.root,
                    EventMask::BUTTON_PRESS,
                    GrabMode::SYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    ButtonIndex::ANY,
                    ModMask::ANY,
                )
                .is_ok();
        } else {
            self.conn
                .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)
                .ok();
            self.popup_grab = false;
        }
    }

    /// Whether a click on top-level `window` counts as "inside" a popup.
    pub(crate) fn is_popup_window(&self, window: Window) -> bool {
        if window == x11rb::NONE {
            return false;
        }
        self.client_key(window)
            .is_some_and(|key| self.clients[key].dismiss_on_outside_click)
    }

    /// Close every mapped dismissible popup. Clients that do not speak
    /// `WM_DELETE_WINDOW` are unmapped, never killed: `XKillClient` would take
    /// down the whole connection of a client that may own other windows.
    pub(crate) fn dismiss_popups(&mut self) {
        let windows: Vec<Window> = self
            .clients
            .iter()
            .filter(|(_, c)| c.dismiss_on_outside_click && c.is_mapped)
            .map(|(_, c)| c.window)
            .collect();
        for window in windows {
            if !self.request_close(window) {
                self.conn.unmap_window(window).ok();
                // Reflect the unmap now; waiting for UnmapNotify kept the
                // synchronous root grab installed one event cycle too long.
                if let Some(key) = self.client_key(window) {
                    if let Some(c) = self.clients.get_mut(key) {
                        c.is_mapped = false;
                    }
                }
            }
        }
        self.sync_popup_grab();
        self.conn.flush().ok();
    }

    /// Close the built-in popup process and any dismissible popup window.
    fn close_popups(&mut self) {
        self.stop_popup_child();
        self.dismiss_popups();
    }

    /// Move every window hidden for another workspace back to its real
    /// position. Hidden windows live at a far-negative x; without this a
    /// restarted (or replaced) window manager would adopt them there.
    fn reveal_hidden_windows(&mut self) {
        for (_, client) in self.clients.iter_mut() {
            if client.offscreen {
                self.conn
                    .configure_window(
                        client.window,
                        &ConfigureWindowAux::new().x(client.geom.x).y(client.geom.y),
                    )
                    .ok();
                client.offscreen = false;
            }
        }
    }

    /// Re-select the workspaces recorded by the previous dwm-rs process.
    fn restore_selected_tags(&mut self, saved: &[u32]) {
        for (mon, &mask) in self.monitors.iter_mut().zip(saved) {
            let mask = mask & TAGMASK;
            if mask != 0 {
                mon.selected_tags = mask;
                mon.switch_tag_settings();
            }
        }
    }

    pub fn quit(&mut self) {
        self.stop_popup_child();
        self.update_focus().ok();
        self.reveal_hidden_windows();
        // Show the final state before dropping the redirect, otherwise the
        // screen would flash with windows still parked off-screen.
        self.present_compositor();
        self.stop_compositor();
        self.conn.flush().ok();
        self.running = false;
    }

    pub fn restart(&mut self) -> Result<()> {
        self.stop_popup_child();
        // Record the visible workspaces and put hidden windows back where they
        // belong, so the new process adopts them in place.
        self.update_focus().ok();
        self.reveal_hidden_windows();
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        // After a package upgrade the running process still points at the old,
        // replaced file: /proc/self/exe ends in " (deleted)". Exec the installed
        // path instead so Alt+Shift+R works without a full session restart.
        let exe = strip_deleted_suffix(exe);

        // Drop any pointer/root button grabs owned by this connection before
        // exec. Normally the socket close does this, but doing it explicitly
        // keeps a failed exec from leaving the session with dead mouse input.
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.conn
            .ungrab_button(ButtonIndex::ANY, self.root, ModMask::ANY)
            .ok();
        self.popup_grab = false;
        // The new process must be able to claim the screen itself.
        self.present_compositor();
        self.stop_compositor();
        self.conn.flush().ok();

        let err = std::os::unix::process::CommandExt::exec(&mut Command::new(exe));
        // exec failed: the grabs were already dropped, so restore them or the
        // session is left with dead keyboard/mouse input until next restart.
        self.start_compositor();
        self.grab_keys().ok();
        self.refresh();
        self.draw_all_bars();
        self.present_compositor();
        Err(anyhow!("failed to restart dwm-rs: {err}"))
    }

    pub fn refresh(&mut self) {
        self.update_geometry().ok();
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.sync_popup_grab();
        self.update_status();
        self.refresh_systray().ok();
        self.conn.flush().ok();
    }

    // ----------------------------------------------------------- status

    /// Width reserved for the tray on one monitor. Upstream's
    /// `getsystraywidth(m)` returns zero on every monitor the tray does not
    /// currently belong to.
    pub(crate) fn systray_width_for(&self, mon_idx: usize) -> u32 {
        if !cfg!(feature = "systray") {
            return 0;
        }
        let Some(tray) = self.systray.as_ref() else {
            return 0;
        };
        if tray.target_monitor_index(&self.monitors, self.focused_monitor, self.config)
            == Some(mon_idx)
        {
            tray.width(self.config)
        } else {
            0
        }
    }

    /// Space reserved for the root-window status text before the systray.
    pub fn status_width(&self, mon_idx: usize) -> u32 {
        let text = self
            .monitors
            .get(mon_idx)
            .map(|m| m.status_text.as_str())
            .unwrap_or("");
        let external = if text.trim().is_empty() {
            0
        } else {
            effective_status_width(self.bar.text_width(text), self.bar.lrpad())
        };
        let modules = if mon_idx == self.focused_monitor {
            &self.system_modules[..]
        } else {
            &[]
        };
        let module_width = modules.iter().fold(0u32, |sum, module| {
            sum.saturating_add(
                self.bar
                    .text_width(&module.text)
                    .saturating_add(self.bar.lrpad()),
            )
        });
        let module_gaps =
            (modules.len().saturating_sub(1) as u32).saturating_mul(self.bar.module_gap());
        let between = if external > 0 && module_width > 0 {
            self.bar.module_gap()
        } else {
            0
        };
        external
            .saturating_add(module_width)
            .saturating_add(module_gaps)
            .saturating_add(between)
    }

    /// Resolve a configured module click using the same rectangles as the
    /// renderer. Coordinates are relative to the bar window.
    pub fn module_click_action(
        &self,
        mon_idx: usize,
        x: i32,
        button: u8,
        modifiers: u16,
    ) -> Option<Action> {
        let monitor = self.monitors.get(mon_idx)?;
        if mon_idx != self.focused_monitor
            || self.system_modules.is_empty()
            || self.status_width(mon_idx) == 0
        {
            return None;
        }
        let tray = if self.config.systray_after_caps_lock_active()
            || self.config.systray_centered
            || self.config.systray_before_network
        {
            0
        } else {
            self.systray_width_for(mon_idx)
        };
        let bar_width = monitor.bar_width.saturating_sub(tray) as i32;
        let status_width = self.status_width(mon_idx).min(bar_width.max(0) as u32) as i32;
        let gap = self
            .bar
            .scaled_px(self.config.status_gap)
            .min(bar_width.max(0) as u32) as i32;
        // Match the renderer's tag + layout prefix when the status slot is
        // wider than the remaining free area. This keeps hitboxes pixel-exact
        // even on narrow monitors.
        let mut content_left = 0i32;
        let occupied = self.occupied_tags(mon_idx);
        for (i, label) in self.config.tags.iter().enumerate() {
            if self.tag_is_drawn(mon_idx, 1u32 << i, occupied) {
                content_left = content_left.saturating_add(
                    (self.bar.workspace_text_width(label) + self.bar.workspace_lrpad()) as i32,
                );
            }
        }
        let symbol = monitor.layout().symbol();
        content_left = content_left
            .saturating_add((self.bar.layout_text_width(symbol) + self.bar.layout_lrpad()) as i32);
        let status_left = (bar_width - status_width - gap).max(content_left);
        let external_width = if monitor.status_text.trim().is_empty() {
            0
        } else {
            effective_status_width(self.bar.text_width(&monitor.status_text), self.bar.lrpad())
                as i32
        };
        let module_left = status_left
            + external_width
            + if external_width > 0 {
                self.bar.module_gap() as i32
            } else {
                0
            };
        let module_right = (bar_width - gap).max(module_left);
        let placements = self.bar.status_module_placements_with_centering(
            &self.system_modules,
            module_left,
            module_right,
            self.config.dynamic_center_module,
        )?;
        crate::modules::module_click_at(&self.system_modules, &placements, x, button, modifiers)
            .map(|click| click.action)
    }

    /// Box `(x, width)` of the right-aligned status-label cluster on monitor
    /// `mon_idx`, immediately left of the external status area.
    pub fn network_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        if self.network_text.is_empty() {
            return None;
        }
        let status_x = self.status_x(mon_idx)?;
        self.bar.network_span(status_x, &self.network_text)
    }

    /// Box `(x, width)` of the Caps Lock indicator on monitor `mon_idx`. In the
    /// default dynamic layout it is part of the centred Caps/clock/tray group;
    /// legacy configurations keep it in the right-side control cluster.
    pub fn caps_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        if self.config.caps_lock_centered_with_clock() {
            return self
                .center_module_layout_for_monitor(mon_idx)
                .and_then(|layout| layout.caps_span);
        }
        let status_x = self.status_x(mon_idx)?;
        Some(self.bar.caps_span(
            self.network_span(mon_idx),
            status_x,
            self.systray_width_for(mon_idx),
            self.config,
            self.caps_lock,
        ))
    }

    /// Box `(x, width)` of the launcher on monitor `mon_idx`, in the
    /// right-side control cluster and left of the status labels. Mirrors
    /// `Bar::draw`; the default Caps/clock/tray group is centred separately.
    pub fn launcher_span(&self, mon_idx: usize) -> Option<(i32, u32)> {
        let status_x = self.status_x(mon_idx)?;
        self.bar.launcher_span_for_status(
            self.network_span(mon_idx),
            status_x,
            self.systray_width_for(mon_idx),
            self.config,
            self.caps_lock,
        )
    }

    /// Shared centre-group geometry for rendering, tray placement and clock
    /// hit-testing. In the default layout Caps Lock, clock and tray are measured
    /// together; the group shifts left when right-side controls encroach, while
    /// the workspace/layout prefix remains a hard left boundary.
    pub(crate) fn center_module_layout_for_monitor(
        &self,
        mon_idx: usize,
    ) -> Option<CenterModuleLayout> {
        let monitor = self.monitors.get(mon_idx)?;
        let occupied = self.occupied_tags(mon_idx);
        let mut left = 0i32;
        for (i, label) in self.config.tags.iter().enumerate() {
            if self.tag_is_drawn(mon_idx, 1u32 << i, occupied) {
                left = left.saturating_add(
                    (self.bar.workspace_text_width(label) + self.bar.workspace_lrpad()) as i32,
                );
            }
        }
        let symbol = monitor.layout().symbol();
        left = left
            .saturating_add((self.bar.layout_text_width(symbol) + self.bar.layout_lrpad()) as i32);

        let network = self.network_span(mon_idx);
        let mut right = self.status_x(mon_idx)?;
        if let Some((network_x, _)) = network {
            right = right.min(network_x);
        }

        let center_caps = self.config.caps_lock_centered_with_clock();
        let legacy_caps = if center_caps {
            None
        } else {
            Some(self.bar.caps_span(
                network,
                self.status_x(mon_idx)?,
                self.systray_width_for(mon_idx),
                self.config,
                self.caps_lock,
            ))
        };
        if center_caps {
            if let Some((launcher_x, _)) = self.launcher_span(mon_idx) {
                right = right.min(launcher_x);
            }
        } else if let Some((caps_x, _)) = legacy_caps {
            right = right.min(caps_x);
        }

        // Preserve the legacy before-status tray reservation only when it is
        // actually using that placement. The centred Caps/clock/tray group is
        // accounted for by the shared geometry below.
        let tray_width = self.systray_width_for(mon_idx);
        if tray_width > 1
            && !self.config.systray_after_caps_lock_active()
            && !self.config.systray_centered
            && self.config.systray_before_network
        {
            let tray_gap = self
                .bar
                .scaled_px(self.config.systray_network_gap)
                .min(i32::MAX as u32) as i32;
            let anchor = legacy_caps.map(|(caps_x, _)| caps_x).unwrap_or(right);
            let tray_left = anchor
                .saturating_sub(tray_width.min(i32::MAX as u32) as i32)
                .saturating_sub(tray_gap);
            right = right.min(tray_left.saturating_sub(tray_gap).max(0));
        }

        if self.config.dynamic_center_module && self.config.systray_centered {
            let active_tray =
                if self.config.show_systray && !self.config.systray_after_caps_lock_active() {
                    tray_width
                } else {
                    0
                };
            let tray_gap = if active_tray > 1 {
                self.bar.scaled_px(self.config.systray_network_gap)
            } else {
                0
            };
            if center_caps {
                self.bar.center_module_layout_with_caps(
                    left,
                    right,
                    monitor.bar_width,
                    &self.clock_text,
                    active_tray,
                    tray_gap,
                    self.bar.caps_icon_size(),
                    self.bar.scaled_px(self.config.systray_network_gap),
                )
            } else {
                self.bar.center_module_layout(
                    left,
                    right,
                    monitor.bar_width,
                    &self.clock_text,
                    active_tray,
                    tray_gap,
                )
            }
        } else {
            let span = self.bar.clock_span(monitor.bar_width, &self.clock_text)?;
            let span_right = span.0.saturating_add(span.1.min(i32::MAX as u32) as i32);
            if span.0 < left || span_right > right {
                return None;
            }
            Some(CenterModuleLayout {
                caps_span: None,
                clock_span: span,
                tray_clock_right: Some(self.bar.clock_text_right_for_span(span)),
            })
        }
    }

    /// Left edge of the status text area: where right-aligned bar content ends.
    fn status_x(&self, mon_idx: usize) -> Option<i32> {
        let full = self.monitors.get(mon_idx)?.bar_width;
        let tray = self.systray_width_for(mon_idx).min(full);
        let is_selected = mon_idx == self.focused_monitor;
        let reserved = if is_selected {
            self.status_width(mon_idx).min(full)
        } else {
            0
        };
        let gap = if reserved > 0 {
            self.bar.scaled_px(self.config.status_gap).min(full) as i32
        } else {
            0
        };
        // After-Caps, clock-following, and legacy before-status tray layouts
        // overlay the full-width bar. Only the legacy far-right mode shortens it.
        let width = if self.config.systray_after_caps_lock_active()
            || self.config.systray_centered
            || self.config.systray_before_network
        {
            full
        } else {
            full.saturating_sub(tray)
        };
        Some(width as i32 - reserved as i32 - gap)
    }

    /// Box `(x, width)` of the first status label for `kind` on monitor
    /// `mon_idx`. `None` when the cluster has no such label (for example no
    /// battery on a desktop).
    pub fn status_label_span(&self, mon_idx: usize, kind: StatusIcon) -> Option<(i32, u32)> {
        let span = self.network_span(mon_idx)?;
        let index = self
            .network_text
            .split_whitespace()
            .position(|label| status_label_kind(label) == Some(kind))?;
        self.bar.status_label_span(span, &self.network_text, index)
    }

    /// The status label under bar x coordinate `x` on monitor `mon_idx`.
    pub fn status_label_at(&self, mon_idx: usize, x: i32) -> Option<StatusIcon> {
        let span = self.network_span(mon_idx)?;
        let index = self
            .bar
            .status_label_index_at(span, &self.network_text, x)?;
        self.network_text
            .split_whitespace()
            .nth(index)
            .and_then(status_label_kind)
    }

    /// Read the root window name, falling back to a fixed label.
    fn read_status_text(&self) -> String {
        let wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.wm_name);
        let net_wm_name = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.net_wm_name);
        // No built-in "dwm-rs <version>" label: with nothing set on the root
        // window the right-hand status area stays empty.
        let external = resolve_status_text(wm_name.as_deref(), net_wm_name.as_deref());
        let legacy_modules = if self.system_text.starts_with("@dwm-modules-v1\n") {
            ""
        } else {
            self.system_text.as_str()
        };
        match (external.is_empty(), legacy_modules.is_empty()) {
            (true, true) => String::new(),
            (false, true) => external,
            (true, false) => legacy_modules.to_owned(),
            (false, false) => format!("{external}  |  {legacy_modules}"),
        }
    }

    /// Root-name change (`xsetroot -name`): redraw only when the text really
    /// differs, since status scripts often rewrite it on a timer.
    pub fn update_status_if_changed(&mut self) {
        let text = self.read_status_text();
        if self.monitors.iter().all(|m| m.status_text == text) {
            return;
        }
        self.apply_status_text(text);
    }

    /// Minute tick: re-read the local time and redraw only when it changed.
    pub fn update_clock(&mut self) {
        // The ticker property arrives once a second; urgent tags blink on
        // that cadence, so redraw while any client is urgent even when the
        // clock text itself has not changed.
        self.urgent_blink = !self.urgent_blink;
        let text = crate::clock::clock_text(self.caps_lock);
        let changed = text != self.clock_text;
        if changed {
            self.clock_text = text;
            self.refresh_systray().ok();
        }
        if changed || self.clients.iter().any(|(_, c)| c.is_urgent) {
            self.draw_all_bars();
        }
    }

    /// XKB state notification: refresh the clock label only when Caps Lock flips.
    pub fn set_caps_lock_from_mods(&mut self, locked_mods: u16) {
        self.set_caps_lock(locked_mods & LOCK != 0);
    }

    /// Fallback for servers without XKB state notifications: use the modifier
    /// bits carried by a keyboard event.
    ///
    /// This must not query the server. `XkbStateNotify` is subscribed at startup
    /// and is authoritative for the Caps key itself, so the event's own bit is
    /// enough here; asking XKB cost a synchronous round trip on every key press
    /// and every key release.
    pub fn update_caps_lock_from_event(&mut self, event_state: u16) {
        self.set_caps_lock(event_state & LOCK != 0);
    }

    fn set_caps_lock(&mut self, caps: bool) {
        if caps == self.caps_lock {
            return;
        }
        self.caps_lock = caps;
        self.clock_text = crate::clock::clock_text(caps);
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    /// Refresh built-in system modules after the ticker publishes a snapshot.
    pub fn update_system_status(&mut self) {
        let text = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.system_status)
            .unwrap_or_default();
        if text == self.system_text {
            return;
        }
        self.system_modules = decode_modules(&text).unwrap_or_default();
        self.system_text = text;
        self.update_status();
    }

    /// The ticker thread published a new network label on the root window.
    pub fn update_network(&mut self) {
        let text = self
            .atoms
            .get_text_opt(&self.conn, self.root, self.atoms.network_status)
            .unwrap_or_default();
        if text == self.network_text {
            // A previous tray manager may still own the selection for a short
            // time while the old WM connection is being torn down by exec.
            // The ticker heartbeat gives us another chance to acquire it.
            if self.systray.as_ref().is_some_and(|tray| tray.failed) {
                self.refresh_systray().ok();
            }
            return;
        }
        self.network_text = text;
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    pub fn update_status(&mut self) {
        let text = self.read_status_text();
        self.apply_status_text(text);
    }

    fn apply_status_text(&mut self, text: String) {
        for mon in &mut self.monitors {
            mon.status_text = text.clone();
        }
        self.refresh_systray().ok();
        self.draw_all_bars();
    }

    pub fn spawn(&mut self, argv: &[&str]) {
        if argv.is_empty() {
            return;
        }
        match Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => Self::track_child(child),
            Err(e) => tracing::error!("failed to spawn {:?}: {e}", argv[0]),
        }
    }

    /// Open the month-calendar popup beneath the actual clock position. The
    /// clock may shift dynamically when right-side controls need more room, so
    /// using the monitor midpoint here would desynchronise the popup from its
    /// overline and clickable bar span.
    pub fn spawn_calendar(&mut self) {
        let monitor_idx = self.focused_monitor;
        let anchor_center = self.monitors.get(monitor_idx).and_then(|monitor| {
            self.center_module_layout_for_monitor(monitor_idx)
                .map(|layout| {
                    monitor
                        .full_geometry
                        .x
                        .saturating_add(layout.clock_span.0)
                        .saturating_add((layout.clock_span.1 / 2) as i32)
                })
        });
        self.spawn_popup(
            PopupKind::Calendar,
            "--calendar",
            anchor_center,
            PopupAnchor::Clock,
        );
    }

    /// Open a status popup hanging exactly below its own bar icon: the popup is
    /// centred on the icon's centre.
    fn spawn_status_popup(&mut self, kind: PopupKind, flag: &str, icon: StatusIcon) {
        let anchor = self.monitors.get(self.focused_monitor).and_then(|mon| {
            self.status_label_span(self.focused_monitor, icon)
                .map(|(x, w)| mon.full_geometry.x + x + (w / 2) as i32)
        });
        self.spawn_popup(kind, flag, anchor, PopupAnchor::Status(icon));
    }

    /// Network status, Wi-Fi networks and the connection editor.
    pub fn spawn_network(&mut self) {
        self.spawn_status_popup(PopupKind::Network, "--network", StatusIcon::Network);
    }

    /// Volume slider.
    pub fn spawn_volume(&mut self) {
        self.spawn_status_popup(PopupKind::Volume, "--volume", StatusIcon::Volume);
    }

    /// Brightness and battery level, below the battery icon.
    pub fn spawn_battery(&mut self) {
        self.spawn_status_popup(PopupKind::System, "--system", StatusIcon::Battery);
    }

    /// Bluetooth controls, opened from the network popup's bar entry.
    pub fn spawn_bluetooth(&mut self) {
        self.spawn_status_popup(PopupKind::Network, "--network", StatusIcon::Bluetooth);
    }

    /// Start `dwm-rs <flag> --geometry <work area> [--bottom]` as a child.
    fn spawn_popup(
        &mut self,
        kind: PopupKind,
        flag: &str,
        anchor_center: Option<i32>,
        anchor: PopupAnchor,
    ) {
        let mut finished = false;
        let mut active_kind = None;
        if let Some((active, child)) = self.popup_child.as_mut() {
            match child.try_wait() {
                Ok(None) => active_kind = Some(*active),
                Ok(Some(_)) => finished = true,
                Err(error) => {
                    // Never drop a possibly-live child after a wait error:
                    // it may still own the global X11 input grabs.
                    tracing::warn!("could not inspect popup child state: {error}; stopping it");
                    let _ = child.kill();
                    let _ = child.wait();
                    finished = true;
                }
            }
        }
        if finished {
            self.popup_child = None;
        }
        if let Some(active) = active_kind {
            // Clicking the same bar item toggles its popup closed. Choosing a
            // different popup replaces the old one instead of stacking grabs.
            self.stop_popup_child();
            if active == kind {
                return;
            }
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let exe = strip_deleted_suffix(exe);
        let area = self
            .monitors
            .get(self.focused_monitor)
            .map(|mon| mon.geometry)
            .unwrap_or(self.screen_rect);
        let geometry = format!("{},{},{},{}", area.x, area.y, area.w, area.h);
        let mut cmd = Command::new(exe);
        cmd.args([flag, "--geometry", &geometry]);
        if !self.config.top_bar {
            cmd.arg("--bottom");
        }
        if let Some(centre) = anchor_center {
            cmd.arg("--anchor-center").arg(centre.to_string());
        }
        match cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => {
                self.popup_child = Some((kind, child));
                self.set_active_popup(self.focused_monitor, anchor);
            }
            Err(e) => {
                self.clear_active_popup();
                tracing::error!("failed to open {flag} popup: {e}");
            }
        }
    }

    /// Launch the built-in menu as a short-lived child process. Reusing the
    /// current executable avoids depending on an external `dmenu` binary while
    /// keeping the WM event loop responsive while the menu owns the keyboard.
    pub fn spawn_menu(&mut self, mode: MenuMode) {
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let exe = strip_deleted_suffix(exe);
        let mode = mode.as_arg().to_owned();
        let area = self
            .monitors
            .get(self.focused_monitor)
            .map(|mon| mon.full_geometry)
            .unwrap_or(self.screen_rect);
        let geometry = format!("{},{},{},{}", area.x, area.y, area.w, area.h);
        let argv = ["--menu", &mode, "--geometry", &geometry];
        match Command::new(exe)
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Keep stderr so menu failures reach the session log instead of
            // vanishing (the menu child has no tracing subscriber of its own).
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => Self::track_child(child),
            Err(e) => tracing::error!("failed to open applications menu: {e}"),
        }
    }

    /// Open the applications menu from the bar launcher and keep the launcher
    /// marked with the same top overline used by the other active popup
    /// controls. A second launcher click toggles this menu closed.
    pub fn spawn_launcher_menu(&mut self, mode: MenuMode) {
        let menu_is_running = if let Some((kind, child)) = self.popup_child.as_mut() {
            if *kind == PopupKind::Menu {
                match child.try_wait() {
                    Ok(None) => true,
                    Ok(Some(_)) => false,
                    Err(error) => {
                        tracing::warn!("could not inspect launcher menu child: {error}");
                        let _ = child.kill();
                        let _ = child.wait();
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        };
        if menu_is_running {
            self.stop_popup_child();
            return;
        }
        // Only one built-in popup/menu child may be active at a time.
        self.stop_popup_child();
        let exe = std::env::current_exe().unwrap_or_else(|_| "/proc/self/exe".into());
        let exe = strip_deleted_suffix(exe);
        let mode = mode.as_arg().to_owned();
        let monitor_idx = self.focused_monitor;
        let area = self
            .monitors
            .get(monitor_idx)
            .map(|mon| mon.full_geometry)
            .unwrap_or(self.screen_rect);
        let geometry = format!("{},{},{},{}", area.x, area.y, area.w, area.h);
        // The bar launcher opens the application menu at the top-centre of
        // the focused monitor, rather than anchoring the popup to the MENU
        // label. `menu_rect` uses the monitor geometry to centre it and keeps
        // the existing top margin. Keyboard-invoked menus use the same layout.
        let mut command = Command::new(exe);
        command.args(["--menu", &mode, "--geometry", &geometry]);
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
        {
            Ok(child) => {
                self.popup_child = Some((PopupKind::Menu, child));
                self.set_active_popup(monitor_idx, PopupAnchor::Launcher);
            }
            Err(error) => {
                tracing::error!("failed to open applications menu: {error}");
            }
        }
    }

    pub fn execute(&mut self, action: Action) {
        match action {
            Action::Spawn(argv) => self.spawn(argv),
            Action::Menu(mode) => self.spawn_menu(mode),
            Action::Calendar => self.spawn_calendar(),
            Action::Network => self.spawn_network(),
            Action::Volume => self.spawn_volume(),
            Action::Battery => self.spawn_battery(),
            Action::Bluetooth => self.spawn_bluetooth(),
            Action::ToggleBar => self.toggle_bar(),
            Action::ToggleVacantTags => self.toggle_vacant_tags(),
            Action::FocusStack(dir) => self.focus_stack(dir),
            Action::FocusDirection(dir) => self.focus_direction(dir),
            Action::CycleWorkspace(dir) => self.cycle_workspace(dir),
            Action::IncNmMaster(d) => self.inc_nmaster(d),
            Action::SetMFact(d) => self.set_mfact(d),
            Action::Zoom => self.zoom(),
            Action::MoveMouse => {
                if cfg!(feature = "mouse") {
                    self.move_mouse();
                }
            }
            Action::ResizeMouse => {
                if cfg!(feature = "mouse") {
                    self.resize_mouse();
                }
            }
            Action::ViewTag(mask) => self.view(mask),
            Action::ToggleViewTag(mask) => self.toggle_view(mask),
            Action::Tag(mask) => self.tag(mask),
            Action::ToggleTag(mask) => self.toggle_tag(mask),
            Action::KillClient => self.kill_client(),
            Action::SetLayout(i) => self.set_layout(i),
            Action::NextLayout => self.next_layout(),
            Action::ToggleGaps => self.toggle_gaps(),
            Action::ToggleFloating => self.toggle_floating(),
            Action::ToggleScratchpad => self.toggle_scratchpad(),
            Action::FocusMon(d) => self.focus_mon(d),
            Action::TagMon(d) => self.tag_mon(d),
            Action::Refresh => self.refresh(),
            Action::Restart => {
                if let Err(e) = self.restart() {
                    tracing::error!("{e}");
                }
            }
            Action::Quit => self.quit(),
        }
    }

    // --------------------------------------------------------- randr / bars

    /// Return the geometry of every active RandR monitor.
    ///
    /// RandR 1.5's `GetMonitors` is preferred: it already collapses cloned
    /// outputs into one logical monitor. Servers without that request are
    /// handled by walking connected outputs and resolving their CRTC, which
    /// avoids treating disabled CRTCs and disconnected outputs as screens.
    /// An empty result tells the caller to fall back to the root window.
    fn randr_monitor_rects(&self) -> Vec<Rect> {
        if !self.randr {
            return Vec::new();
        }
        let mut rects = Vec::new();
        if let Ok(cookie) = self.conn.randr_get_monitors(self.root, true) {
            if let Ok(reply) = cookie.reply() {
                for mon in reply.monitors {
                    if mon.width > 0 && mon.height > 0 {
                        rects.push(Rect::new(
                            mon.x as i32,
                            mon.y as i32,
                            mon.width as u32,
                            mon.height as u32,
                        ));
                    }
                }
            }
        }
        if rects.is_empty() {
            if let Ok(cookie) = self.conn.randr_get_screen_resources_current(self.root) {
                if let Ok(resources) = cookie.reply() {
                    let mut seen_crtcs = Vec::new();
                    for output in resources.outputs {
                        let Ok(cookie) =
                            self.conn.randr_get_output_info(output, x11rb::CURRENT_TIME)
                        else {
                            continue;
                        };
                        let Ok(info) = cookie.reply() else {
                            continue;
                        };
                        if info.connection != x11rb::protocol::randr::Connection::CONNECTED
                            || info.crtc == 0
                            || seen_crtcs.contains(&info.crtc)
                        {
                            continue;
                        }
                        seen_crtcs.push(info.crtc);
                        let Ok(cookie) = self
                            .conn
                            .randr_get_crtc_info(info.crtc, x11rb::CURRENT_TIME)
                        else {
                            continue;
                        };
                        let Ok(crtc) = cookie.reply() else {
                            continue;
                        };
                        if crtc.width > 0 && crtc.height > 0 {
                            rects.push(Rect::new(
                                crtc.x as i32,
                                crtc.y as i32,
                                crtc.width as u32,
                                crtc.height as u32,
                            ));
                        }
                    }
                }
            }
        }
        normalize_rects(rects)
    }

    /// Detect active RandR monitors and rebuild our monitors when the geometry
    /// changes. Falls back to a single monitor when RandR is unavailable.
    pub fn update_geometry(&mut self) -> Result<()> {
        let mut rects = self.randr_monitor_rects();
        if rects.is_empty() {
            rects.push(self.screen_rect);
        }
        if rects.len() == self.monitors.len()
            && rects
                .iter()
                .zip(&self.monitors)
                .all(|(a, m)| *a == m.full_geometry)
        {
            return Ok(());
        }

        // Preserve all per-monitor state across hotplug. Upstream's
        // updategeom() keeps the same Monitor objects; rebuilding them from
        // scratch here would silently reset tags, layouts and the focus stack.
        let old_monitors = std::mem::take(&mut self.monitors);
        let last = old_monitors.len().saturating_sub(1);
        let mut monitors = Vec::with_capacity(rects.len());
        for (i, rect) in rects.into_iter().enumerate() {
            let old = old_monitors.get(i).or_else(|| old_monitors.get(last));
            let win = if i < old_monitors.len() {
                old_monitors[i].bar_window
            } else {
                self.conn.generate_id()?
            };
            let mut mon = Monitor::new(i, rect, win);
            if let Some(old) = old {
                mon.bar_created = i < old_monitors.len() && old.bar_created;
                mon.master_count = old.master_count;
                mon.master_factor = old.master_factor;
                mon.layout_slots = old.layout_slots;
                mon.selected_layout = old.selected_layout;
                mon.selected_tags = old.selected_tags;
                mon.previous_tags = old.previous_tags;
                mon.selected_tagset = old.selected_tagset;
                mon.pertag = old.pertag;
                mon.current_tag = old.current_tag;
                mon.status_text = old.status_text.clone();
                mon.showbar = old.showbar;
                if old.full_geometry == rect {
                    // An unchanged output keeps its applied caches; otherwise
                    // the first arrange after hotplug would reconfigure it.
                    mon.bar_applied = old.bar_applied;
                    mon.restack_applied = old.restack_applied.clone();
                }
            }
            monitors.push(mon);
        }

        // Release bar windows belonging to outputs that disappeared.
        for old in old_monitors.iter().skip(monitors.len()) {
            if old.bar_created {
                self.conn.destroy_window(old.bar_window).ok();
            }
        }

        // Remap client monitor indices and rebuild insertion/focus order.
        let new_last = monitors.len().saturating_sub(1);
        for (_, client) in self.clients.iter_mut() {
            client.monitor = client.monitor.min(new_last);
        }
        for (new_idx, mon) in monitors.iter_mut().enumerate() {
            if let Some(old) = old_monitors.get(new_idx) {
                mon.clients = old
                    .clients
                    .iter()
                    .copied()
                    .filter(|k| self.clients.contains(*k))
                    .collect();
                mon.stack = old
                    .stack
                    .iter()
                    .copied()
                    .filter(|k| self.clients.contains(*k))
                    .collect();
            }
        }
        // Clients from removed outputs move to the last output. Iterate in
        // reverse so the old head stays at the head of the merged stack.
        for old_idx in (0..old_monitors.len()).rev() {
            if old_idx < monitors.len() {
                continue;
            }
            let target = new_last;
            for &k in old_monitors[old_idx].clients.iter().rev() {
                if self.clients.contains(k) && !monitors[target].clients.contains(&k) {
                    monitors[target].clients.push(k);
                }
            }
            for &k in old_monitors[old_idx].stack.iter().rev() {
                if self.clients.contains(k) {
                    monitors[target].attach(k);
                }
            }
        }

        let old_count = old_monitors.len();
        self.monitors = monitors;
        self.focused_monitor = self.focused_monitor.min(new_last);

        // Preserve each monitor's `showbar` state; `create_bar_windows()` would
        // reset a user-toggled bar back to the config default.
        let bar_height = self.bar.height;
        for mon in &mut self.monitors {
            mon.sync_geometry(bar_height, self.config.top_bar);
        }
        self.place_bar_windows()?;
        if old_count != self.monitors.len() {
            self.focus_visible();
        }
        let count = self.monitors.len();
        for i in 0..count {
            self.arrange(i);
        }
        self.update_focus()?;
        Ok(())
    }

    // -------------------------------------------------------------- systray

    pub fn refresh_systray(&mut self) -> Result<()> {
        if !cfg!(feature = "systray") {
            return Ok(());
        }
        // On a fast `exec` restart the previous X connection can take a short
        // moment to release _NET_SYSTEM_TRAY_S0. Do not leave the tray
        // permanently disabled after one failed startup attempt: the status
        // ticker heartbeat calls this method again and lets us retry.
        if self.systray.as_ref().is_some_and(|tray| tray.failed) {
            match Systray::start(&self.conn, &self.atoms, self.root, self.config) {
                Ok(Some(tray)) => self.systray = Some(tray),
                Ok(None) => self.systray = None,
                Err(error) => tracing::warn!("could not retry system tray startup: {error}"),
            }
        }
        let target = self.systray.as_ref().and_then(|tray| {
            tray.target_monitor_index(&self.monitors, self.focused_monitor, self.config)
        });
        let (status_width, controls_left, caps_right, clock_text_right) = match target {
            Some(idx) => {
                let caps = self.caps_span(idx);
                let tray_controls_left = if self.config.caps_lock_centered_with_clock() {
                    self.launcher_span(idx).map(|(x, _)| x)
                } else {
                    caps.map(|(x, _)| x)
                };
                (
                    self.status_width(idx),
                    // In the new centred group, the launcher is the first
                    // control to the right of the clock/tray. Legacy modes keep
                    // their Caps-left anchor for compatibility.
                    tray_controls_left,
                    caps.map(|(x, width)| x.saturating_add(width.min(i32::MAX as u32) as i32)),
                    if self.config.systray_after_caps_lock_active() {
                        None
                    } else {
                        self.center_module_layout_for_monitor(idx)
                            .and_then(|layout| layout.tray_clock_right)
                    },
                )
            }
            None => (self.status_width(self.focused_monitor), None, None, None),
        };
        if let Some(tray) = self.systray.as_mut() {
            tray.refresh(
                &self.conn,
                &self.monitors,
                self.focused_monitor,
                self.config,
                self.bar.height,
                self.bar.font.cap_center_y(self.bar.height),
                status_width,
                controls_left,
                caps_right,
                clock_text_right,
            )?;
        }
        Ok(())
    }

    pub fn handle_tray_message(&mut self, window: Window, data: [u32; 5]) -> Result<()> {
        let Some(tray) = self.systray.as_ref() else {
            return Ok(());
        };
        if tray.window != window {
            return Ok(());
        }
        if data[1] != crate::systray::SYSTEM_TRAY_REQUEST_DOCK {
            return Ok(());
        }
        let icon = data[2];
        if icon == 0
            || icon == self.root
            || icon == self.wm_check
            || self.client_key(icon).is_some()
            || self.monitors.iter().any(|m| m.bar_window == icon)
        {
            return Ok(());
        }
        let atoms = self.atoms;
        if let Some(tray) = self.systray.as_mut() {
            tray.handle_dock_request(&self.conn, &atoms, icon, self.root, self.config)?;
        }
        self.refresh_systray()
    }

    pub(crate) fn update_systray_icon_state(&mut self, window: Window) {
        let atoms = self.atoms;
        if let Some(tray) = self.systray.as_mut() {
            if let Err(err) = tray.update_icon_state(&self.conn, &atoms, window) {
                tracing::warn!("failed to update tray icon state: {err}");
            }
        }
    }

    pub(crate) fn on_systray_icon_map(&mut self, window: Window) {
        let atoms = self.atoms;
        if let Some(tray) = self.systray.as_mut() {
            if let Err(err) = tray.on_icon_map(&self.conn, &atoms, window) {
                tracing::warn!("failed to activate tray icon: {err}");
            }
        }
    }

    // ------------------------------------------------------- mouse support

    fn move_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, mut start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let Some(ptr) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let (px, py) = (ptr.root_x as i32, ptr.root_y as i32);
        if self.clients[key].is_fullscreen {
            self.set_fullscreen(key, false);
            if let Some(c) = self.clients.get(key) {
                start = c.geom;
            }
        }
        let floating = self.clients[key].is_floating
            || self.monitors[mon_idx].layout() == LayoutKind::Floating;

        // A failed grab (e.g. `AlreadyGrabbed`) must not enter the nested loop:
        // no ButtonRelease would ever arrive and the WM would hang.
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            return;
        }

        let frame_interval = if cfg!(feature = "refresh-rate") {
            Some(mouse_frame_interval(self.config.refresh_rate))
        } else {
            None
        };
        let mut last_frame = Instant::now();

        // Smooth dragging: coalesce queued motion events and let Present's
        // completion notification pace geometry updates. Applying the window
        // move immediately after a frame completes keeps the next request a
        // full refresh away from the vblank; a wall-clock sleep can instead
        // land the request just before it, where the server may fall back to
        // an unsynchronized copy. The final position is applied on release.
        let mut applied = (start.x, start.y);
        let mut released = false;
        while !released {
            let Ok(first) = self.conn.wait_for_event() else {
                break;
            };
            let mut motion = None;
            let mut next = Some(first);
            while let Some(evt) = next.take() {
                self.check_for_resume();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.observe(&self.conn, &evt);
                }
                match evt {
                    x11rb::protocol::Event::MotionNotify(e) => motion = Some(e),
                    x11rb::protocol::Event::ButtonRelease(_) => released = true,
                    other => self.deferred_events.push_back(other),
                }
                if released {
                    break;
                }
                next = self.conn.poll_for_event().ok().flatten();
            }
            if let Some(e) = motion {
                let Some(c) = self.clients.get_mut(key) else {
                    break;
                };
                let x = start.x + (e.root_x as i32 - px);
                let y = start.y + (e.root_y as i32 - py);
                if x != c.geom.x || y != c.geom.y {
                    c.geom.x = x;
                    c.geom.y = y;
                    if floating {
                        c.remember_floating_geom();
                    }
                }
            }
            let desired = match self.clients.get(key) {
                Some(client) => (client.geom.x, client.geom.y),
                None => break,
            };
            // Wait for the compositor to accept another frame before moving
            // the real window. With a compositor, Present completion is the
            // pacing clock and no wall-clock sleep is needed. Without one, the
            // refresh-rate cap still protects direct rendering.
            let compositor_active = self.compositor.as_ref().is_some_and(Compositor::is_active);
            let ready =
                !compositor_active || self.compositor.as_ref().is_some_and(Compositor::ready);
            if ready && desired != applied {
                self.conn
                    .configure_window(win, &ConfigureWindowAux::new().x(desired.0).y(desired.1))
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.move_window(win, desired.0, desired.1);
                }
                applied = desired;
            }
            self.present_compositor();
            let _ = self.conn.flush();
            if !released && !compositor_active {
                pace_mouse_frame(frame_interval, &mut last_frame);
            }
        }

        // Apply the final position even if a frame was still in flight when
        // the button was released.
        if let Some(client) = self.clients.get(key) {
            let desired = (client.geom.x, client.geom.y);
            if desired != applied {
                self.conn
                    .configure_window(win, &ConfigureWindowAux::new().x(desired.0).y(desired.1))
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.move_window(win, desired.0, desired.1);
                }
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        // ICCCM: tell the client its final geometry (the resize path already
        // does this; the move path must too).
        self.send_configure_notify(key);
        self.present_compositor();
        let _ = self.conn.flush();
    }

    fn resize_mouse(&mut self) {
        let Some(key) = self.focused_client() else {
            return;
        };
        let (win, mut start, mon_idx) = {
            let c = &self.clients[key];
            (c.window, c.geom, c.monitor)
        };
        let Some(ptr) = self
            .conn
            .query_pointer(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let (px, py) = (ptr.root_x as i32, ptr.root_y as i32);
        if self.clients[key].is_fullscreen {
            self.set_fullscreen(key, false);
            if let Some(c) = self.clients.get(key) {
                start = c.geom;
            }
        }
        let floating = self.clients[key].is_floating
            || self.monitors[mon_idx].layout() == LayoutKind::Floating;
        let hints = self.clients[key].hints;

        // A failed grab must not enter the nested loop: no ButtonRelease would
        // ever arrive and the WM would hang.
        let grabbed = self
            .conn
            .grab_pointer(
                false,
                win,
                EventMask::BUTTON_MOTION | EventMask::BUTTON_RELEASE,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                self.root,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == GrabStatus::SUCCESS);
        if !grabbed {
            return;
        }

        let frame_interval = if cfg!(feature = "refresh-rate") {
            Some(mouse_frame_interval(self.config.refresh_rate))
        } else {
            None
        };
        let mut last_frame = Instant::now();

        // Smooth resizing: coalesce queued motion events and let Present's
        // completion notification pace geometry updates. The final size is
        // applied on release, even if a frame was still in flight.
        let mut applied = (start.w, start.h);
        let mut released = false;
        // Keep the real X border for the whole drag. BitForget gravity is
        // re-armed before every size change, so the server never retains
        // the old backing pixmap (border included) in the resized one.
        let border = self
            .clients
            .get(key)
            .map_or(self.config.border_px, |c| c.border_width);
        while !released {
            let Ok(first) = self.conn.wait_for_event() else {
                break;
            };
            let mut motion = None;
            let mut next = Some(first);
            while let Some(evt) = next.take() {
                self.check_for_resume();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.observe(&self.conn, &evt);
                }
                match evt {
                    x11rb::protocol::Event::MotionNotify(e) => motion = Some(e),
                    x11rb::protocol::Event::ButtonRelease(_) => released = true,
                    other => self.deferred_events.push_back(other),
                }
                if released {
                    break;
                }
                next = self.conn.poll_for_event().ok().flatten();
            }
            if let Some(e) = motion {
                let Some(c) = self.clients.get_mut(key) else {
                    break;
                };
                let w = (start.w as i32 + (e.root_x as i32 - px)).max(1) as u32;
                let h = (start.h as i32 + (e.root_y as i32 - py)).max(1) as u32;
                let proposed = Rect::new(start.x, start.y, w, h);
                let rect = if self.config.resize_hints {
                    hints.apply(proposed, true, self.bar.height)
                } else {
                    proposed
                };
                if rect.w != c.geom.w || rect.h != c.geom.h {
                    c.geom.w = rect.w;
                    c.geom.h = rect.h;
                    if floating {
                        c.remember_floating_geom();
                    }
                }
            }
            let desired = match self.clients.get(key) {
                Some(client) => (client.geom.w, client.geom.h),
                None => break,
            };
            let compositor_active = self.compositor.as_ref().is_some_and(Compositor::is_active);
            let ready =
                !compositor_active || self.compositor.as_ref().is_some_and(Compositor::ready);
            if ready && desired != applied {
                if desired.0 != applied.0 || desired.1 != applied.1 {
                    self.prepare_client_resize(win);
                }
                self.conn
                    .configure_window(
                        win,
                        &ConfigureWindowAux::new().width(desired.0).height(desired.1),
                    )
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.resize_window(
                        &self.conn,
                        win,
                        desired.0.min(u32::from(u16::MAX)) as u16,
                        desired.1.min(u32::from(u16::MAX)) as u16,
                        border,
                    );
                }
                applied = desired;
            }
            self.present_compositor();
            let _ = self.conn.flush();
            if !released && !compositor_active {
                pace_mouse_frame(frame_interval, &mut last_frame);
            }
        }

        // Apply the final size even if a frame was still in flight when the
        // button was released.
        if let Some(client) = self.clients.get(key) {
            let desired = (client.geom.w, client.geom.h);
            if desired != applied {
                if desired.0 != applied.0 || desired.1 != applied.1 {
                    self.prepare_client_resize(win);
                }
                self.conn
                    .configure_window(
                        win,
                        &ConfigureWindowAux::new().width(desired.0).height(desired.1),
                    )
                    .ok();
                if let Some(compositor) = self.compositor.as_mut() {
                    compositor.resize_window(
                        &self.conn,
                        win,
                        desired.0.min(u32::from(u16::MAX)) as u16,
                        desired.1.min(u32::from(u16::MAX)) as u16,
                        border,
                    );
                }
            }
        }
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.send_configure_notify(key);
        self.present_compositor();
        let _ = self.conn.flush();
    }

    /// Resolve the keysym selected by the event's shift state.
    pub fn keysym_for(&self, keycode: u8, state: u16) -> u32 {
        let level = if state & CLEANMASK & crate::keys::SHIFT != 0 {
            1
        } else {
            0
        };
        self.keymap
            .lookup(keycode, level)
            .or_else(|| self.keymap.lookup(keycode, 0))
            .unwrap_or(0)
    }

    pub fn mods_for(&self, state: u16) -> u16 {
        state & CLEANMASK
    }

    pub fn reload_keymap(&mut self) -> Result<()> {
        let reply = self
            .conn
            .get_keyboard_mapping(
                self.conn.setup().min_keycode,
                self.conn.setup().max_keycode - self.conn.setup().min_keycode + 1,
            )?
            .reply()?;
        self.keymap = KeyMap::new(
            self.conn.setup().min_keycode,
            reply.keysyms_per_keycode,
            reply.keysyms.clone(),
        );
        self.grab_keys()
    }
}

impl Drop for Wm {
    fn drop(&mut self) {
        // A popup owns a separate X11 connection and its own input grabs, so
        // dropping the WM connection alone would not close that window.
        self.stop_popup_child();
        // Release the Composite overlay and the screen selection on every exit
        // path, not just the explicit quit/restart ones.
        self.stop_compositor();
    }
}

/// Define the root window's pointer as the classic `left_ptr` glyph.
/// Failure is non-fatal: the WM works without a custom cursor.
fn set_root_cursor(conn: &RustConnection, root: Window) {
    const XC_LEFT_PTR: u16 = 68;
    let Ok(font) = conn.generate_id() else { return };
    let Ok(cursor) = conn.generate_id() else {
        return;
    };
    if conn.open_font(font, b"cursor").is_err() {
        return;
    }
    let created = conn.create_glyph_cursor(
        cursor,
        font,
        font,
        XC_LEFT_PTR,
        XC_LEFT_PTR + 1,
        0,
        0,
        0,
        0xffff,
        0xffff,
        0xffff,
    );
    if created.is_ok() {
        conn.change_window_attributes(root, &ChangeWindowAttributesAux::new().cursor(cursor))
            .ok();
        // The window keeps its own reference; the id is no longer needed.
        conn.free_cursor(cursor).ok();
    }
    conn.close_font(font).ok();
}

/// Read the fields of `WM_NORMAL_HINTS` we honour.
pub(crate) fn read_size_hints(atoms: &Atoms, conn: &RustConnection, window: Window) -> SizeHints {
    // XSizeHints field order (Xutil.h): flags, x, y, width, height, min*,
    // max*, width_inc, height_inc, min_aspect.x/y, max_aspect.x/y, base*.
    const P_MIN_SIZE: u32 = 1 << 4;
    const P_MAX_SIZE: u32 = 1 << 5;
    const P_RESIZE_INC: u32 = 1 << 6;
    const P_ASPECT: u32 = 1 << 7;
    const P_BASE_SIZE: u32 = 1 << 8;

    let values = atoms.get_u32(conn, window, atoms.wm_normal_hints);
    let get = |i: usize| values.get(i).copied().unwrap_or(0);
    let flags = get(0);
    let mut hints = SizeHints::default();

    if flags & P_BASE_SIZE != 0 {
        hints.base_w = get(15);
        hints.base_h = get(16);
    } else if flags & P_MIN_SIZE != 0 {
        hints.base_w = get(5);
        hints.base_h = get(6);
    }
    if flags & P_RESIZE_INC != 0 {
        hints.width_inc = get(9);
        hints.height_inc = get(10);
    }
    if flags & P_MAX_SIZE != 0 {
        hints.max_w = get(7);
        hints.max_h = get(8);
    }
    if flags & P_MIN_SIZE != 0 {
        hints.min_w = get(5);
        hints.min_h = get(6);
    } else if flags & P_BASE_SIZE != 0 {
        hints.min_w = get(15);
        hints.min_h = get(16);
    }
    if flags & P_ASPECT != 0 && get(11) > 0 && get(12) > 0 && get(13) > 0 && get(14) > 0 {
        hints.min_aspect = (get(11), get(12));
        hints.max_aspect = (get(13), get(14));
    }
    hints
}

/// Next layout in configured order. `NextLayout` used to flip between two
/// remembered slots, which could never reach all configured layouts.
fn next_layout_kind(layouts: &[LayoutKind], current: LayoutKind) -> LayoutKind {
    if layouts.is_empty() {
        return current;
    }
    let pos = layouts
        .iter()
        .position(|&kind| kind == current)
        .unwrap_or(0);
    layouts[(pos + 1) % layouts.len()]
}

/// The layout `ToggleGaps` switches to: plain tiling when the gapped layout is
/// active, the gapped layout from everywhere else. Unchanged when the gapped
/// layout is not configured.
fn toggle_gap_layout(layouts: &[LayoutKind], current: LayoutKind) -> LayoutKind {
    if !layouts.contains(&LayoutKind::ClockwiseGaps) {
        return current;
    }
    match current {
        LayoutKind::ClockwiseGaps if layouts.contains(&LayoutKind::Clockwise) => {
            LayoutKind::Clockwise
        }
        LayoutKind::ClockwiseGaps => current,
        _ => LayoutKind::ClockwiseGaps,
    }
}

/// Put RandR rectangles into a stable top-to-bottom, left-to-right order and
/// drop duplicates. Cloned outputs can otherwise produce two bars/tag sets on
/// the same screen, and an unordered reply would shuffle per-monitor state on
/// every hotplug event.
fn normalize_rects(mut rects: Vec<Rect>) -> Vec<Rect> {
    rects.retain(|r| r.w > 0 && r.h > 0);
    rects.sort_by_key(|r| (r.y, r.x));
    rects.dedup();
    rects
}

#[cfg(test)]
mod tests {
    #[test]
    fn compositor_backoff_doubles_and_is_capped() {
        let mut delay = super::COMPOSITOR_RETRY_MIN;
        let mut seen = Vec::new();
        for _ in 0..8 {
            seen.push(delay);
            delay = super::next_compositor_backoff(delay);
        }
        assert_eq!(seen[1], seen[0] * 2);
        assert_eq!(delay, super::COMPOSITOR_RETRY_MAX);
    }

    use super::{
        client_geometry_requires_forget, mouse_frame_interval, next_layout_kind, normalize_rects,
        opaque_border, strip_deleted_suffix, toggle_gap_layout,
    };
    use crate::layout::LayoutKind;
    use crate::util::Rect;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn mouse_update_rate_is_bounded_and_never_zero() {
        assert_eq!(
            mouse_frame_interval(60),
            Duration::from_nanos(1_000_000_000 / 60)
        );
        assert_eq!(
            mouse_frame_interval(0),
            Duration::from_nanos(1_000_000_000 / 60)
        );
        assert_eq!(
            mouse_frame_interval(u32::MAX),
            Duration::from_nanos(1_000_000_000 / 240)
        );
    }

    #[test]
    fn directional_score_prefers_nearest_in_direction() {
        use super::Direction;
        let cur = (0, 0);
        assert_eq!(
            super::directional_score(cur, (10, 0), Direction::Right),
            Some(10)
        );
        assert_eq!(
            super::directional_score(cur, (-10, 0), Direction::Right),
            None
        );
        assert_eq!(
            super::directional_score(cur, (0, 5), Direction::Right),
            None
        );
        assert_eq!(
            super::directional_score(cur, (10, 4), Direction::Right),
            Some(14)
        );
        assert_eq!(
            super::directional_score(cur, (-3, -7), Direction::Left),
            Some(10)
        );
        assert_eq!(
            super::directional_score(cur, (4, 10), Direction::Down),
            Some(14)
        );
        assert_eq!(
            super::directional_score(cur, (-2, -9), Direction::Up),
            Some(11)
        );
        assert_eq!(
            super::directional_score(cur, (0, -1), Direction::Down),
            None
        );
    }

    #[test]
    fn doubled_centre_includes_border() {
        let client = super::Client::test(1, super::Rect::new(10, 20, 100, 50));
        // Outer size 102x52 with the default 1px border.
        assert_eq!(super::doubled_centre(&client), (2 * 10 + 102, 2 * 20 + 52));
    }

    #[test]
    fn bit_gravity_is_rearmed_for_size_or_border_changes_not_moves() {
        let old = Rect::new(10, 20, 640, 480);
        assert!(!client_geometry_requires_forget(
            old,
            1,
            Rect::new(30, 40, 640, 480),
            1,
        ));
        assert!(client_geometry_requires_forget(
            old,
            1,
            Rect::new(10, 20, 800, 480),
            1,
        ));
        assert!(client_geometry_requires_forget(old, 1, old, 0));
    }

    #[test]
    fn border_colours_are_opaque_argb() {
        assert_eq!(opaque_border(0x00_5577), 0xff_005577);
        assert_eq!(opaque_border(0xff_abcdef), 0xff_abcdef);
    }

    #[test]
    fn toggle_gaps_switches_between_plain_and_gapped_tiling() {
        let layouts = [
            LayoutKind::Clockwise,
            LayoutKind::Floating,
            LayoutKind::Monocle,
            LayoutKind::ClockwiseGaps,
        ];
        assert_eq!(
            toggle_gap_layout(&layouts, LayoutKind::Clockwise),
            LayoutKind::ClockwiseGaps
        );
        assert_eq!(
            toggle_gap_layout(&layouts, LayoutKind::ClockwiseGaps),
            LayoutKind::Clockwise
        );
        // From floating or monocle it enters the gapped layout.
        assert_eq!(
            toggle_gap_layout(&layouts, LayoutKind::Floating),
            LayoutKind::ClockwiseGaps
        );
        assert_eq!(
            toggle_gap_layout(&layouts, LayoutKind::Monocle),
            LayoutKind::ClockwiseGaps
        );
        // Without the gapped layout configured the key does nothing.
        assert_eq!(
            toggle_gap_layout(&layouts[..3], LayoutKind::Clockwise),
            LayoutKind::Clockwise
        );
        // Without plain tiling configured it stays put instead of vanishing.
        let only_gaps = [LayoutKind::ClockwiseGaps, LayoutKind::Monocle];
        assert_eq!(
            toggle_gap_layout(&only_gaps, LayoutKind::ClockwiseGaps),
            LayoutKind::ClockwiseGaps
        );
    }

    #[test]
    fn next_layout_cycles_every_configured_layout() {
        let layouts = [
            LayoutKind::Clockwise,
            LayoutKind::Floating,
            LayoutKind::Monocle,
            LayoutKind::ClockwiseGaps,
        ];
        assert_eq!(
            next_layout_kind(&layouts, LayoutKind::Clockwise),
            LayoutKind::Floating
        );
        assert_eq!(
            next_layout_kind(&layouts, LayoutKind::Floating),
            LayoutKind::Monocle
        );
        assert_eq!(
            next_layout_kind(&layouts, LayoutKind::Monocle),
            LayoutKind::ClockwiseGaps
        );
        assert_eq!(
            next_layout_kind(&layouts, LayoutKind::ClockwiseGaps),
            LayoutKind::Clockwise
        );
    }

    #[test]
    fn restart_path_ignores_deleted_suffix() {
        assert_eq!(
            strip_deleted_suffix(PathBuf::from("/usr/bin/dwm-rs (deleted)")),
            PathBuf::from("/usr/bin/dwm-rs")
        );
        assert_eq!(
            strip_deleted_suffix(PathBuf::from("/usr/bin/dwm-rs")),
            PathBuf::from("/usr/bin/dwm-rs")
        );
    }

    #[test]
    fn randr_rects_are_sorted_and_deduplicated() {
        let rects = normalize_rects(vec![
            Rect::new(1920, 0, 1080, 1920),
            Rect::new(0, 0, 1920, 1080),
            Rect::new(1920, 0, 1080, 1920),
            Rect::new(0, 0, 1920, 1080),
        ]);
        assert_eq!(
            rects,
            vec![Rect::new(0, 0, 1920, 1080), Rect::new(1920, 0, 1080, 1920),]
        );
    }

    #[test]
    fn randr_rects_keep_negative_offsets_and_drop_empty() {
        let rects = normalize_rects(vec![
            Rect::new(0, 200, 1920, 1080),
            Rect::new(-1920, 0, 1920, 1080),
            Rect::new(0, 0, 0, 1080),
            Rect::new(0, 0, 1920, 0),
        ]);
        assert_eq!(
            rects,
            vec![
                Rect::new(-1920, 0, 1920, 1080),
                Rect::new(0, 200, 1920, 1080),
            ]
        );
    }
}
