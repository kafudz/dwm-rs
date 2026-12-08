//! A small built-in compositor.
//!
//! Without a compositor every client paints directly into the scan-out
//! buffer. Moving or resizing a window therefore updates the visible screen
//! while the display is being scanned, which is the tearing seen during
//! window drags. Presenting only the bar through Present is not enough: the
//! client windows still bypass it.
//!
//! This module implements the same core mechanism picom uses:
//!
//! 1. Redirect every child of the root window with `Composite` manual update,
//!    so the X server stores each top-level window in an off-screen pixmap
//!    instead of painting it directly.
//! 2. Track changes with `Damage` and keep the stacking order from the root
//!    window's child list. Damage is watched for every window in the tree,
//!    because a top-level's storage also contains its descendants (the bar's
//!    embedded tray icons, for example).
//! 3. Before sampling client pixmaps, use an X Sync screen fence to wait for
//!    rendering requests already dispatched by all clients on this X screen.
//!    The fence is polled (QueryFence), never awaited server-side: AwaitFence
//!    stalls the whole connection, and after deep sleep a slow GPU froze dwm.
//! 4. Paint the root background and every visible window into one of two
//!    full-screen back buffers with `Render`.
//! 5. Trigger the same buffer's fence after composition and pass it to Present,
//!    so the server cannot read the output before our Render work has completed.
//!
//! Four invariants are load-bearing and must not be relaxed:
//!
//! * X Sync is used in two ordered phases. Before painting, TriggerFence +
//!   a polled QueryFence waits for already-dispatched client rendering on this
//!   screen (without ever blocking the connection); after painting, the fence
//!   is triggered again and passed to Present so the compositor's own Render
//!   work is complete before the output is consumed.
//! * A submitted pixmap belongs to the server until `PresentIdleNotify`.
//!   `CompleteNotify` is NOT that signal; releasing a buffer on completion let
//!   the next frame's background pass overwrite pixels a copy was still
//!   reading, which showed the wallpaper through opaque windows.
//! * The copy path is a FALLBACK, never a permanent state. A driver routinely
//!   refuses one page flip while it re-initialises after a modeset or a resume
//!   from suspend. Latching copy mode on that single downgrade made tearing
//!   return after every sleep and never recover, so the decision is debounced
//!   and reversible.
//! * Recovery is SELF-CONTAINED. Deep sleep invalidates the overlay, the
//!   Present event context, the damage objects and the selection ownership, so
//!   the only reliable repair is a full teardown and re-init. Waiting for the
//!   window manager to notice `needs_restart()` left the session on direct
//!   rendering (tearing) forever, because nothing polled it. The compositor
//!   therefore restarts itself, with bounded backoff.
//!
//! The overlay window has an empty input shape, so pointer and keyboard input
//! still reach the redirected windows underneath it. If any required
//! extension is missing (or another compositor already owns the screen), the
//! compositor stays disabled and dwm keeps its normal direct-rendering path.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::{self, ConnectionExt as CompositeConnectionExt, Redirect};
use x11rb::protocol::damage::{self, ConnectionExt as DamageConnectionExt, ReportLevel};
use x11rb::protocol::present::{
    self as present_proto, ConnectionExt as PresentConnectionExt, EventMask as PresentEventMask,
};
use x11rb::protocol::randr::ConnectionExt as RandrConnectionExt;
use x11rb::protocol::render::{
    self, Color, ConnectionExt as RenderConnectionExt, CreatePictureAux, PictOp, Pictformat,
    Picture, Repeat,
};
use x11rb::protocol::shape::{self, ConnectionExt as ShapeConnectionExt, SK, SO};
use x11rb::protocol::sync::{self, ConnectionExt as SyncConnectionExt, Fence};
use x11rb::protocol::xfixes::{ConnectionExt as XfixesConnectionExt, Region};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConnectionExt as XprotoConnectionExt,
    CreateWindowAux, EventMask, ImageFormat, MapState, Pixmap, Rectangle, Visualid, Window,
    WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::present;

/// X Present protocol bit for `PresentOptionCopy`.
const PRESENT_OPTION_COPY: u32 = 1 << 1;

/// Precise damage rectangles are kept up to this count. Beyond it the frame
/// falls back to the bounding box, which is still correct but copies more
/// pixels than strictly necessary.
const MAX_DAMAGE_RECTS: usize = 32;

/// A submitted frame that never completes must not wedge the pipeline. Two
/// seconds is far beyond any plausible vertical blank interval.
const PENDING_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Consecutive frames abandoned because a window surface was missing. Bounded
/// so a genuinely dead window cannot stall presentation forever.
const MAX_HOLE_RETRIES: u8 = 3;

/// Consecutive flip→copy downgrades tolerated before `Auto` switches to the
/// damage-limited copy path. One downgrade during a modeset or resume is
/// normal and must not disable page flips for the rest of the session.
const COPY_DOWNGRADE_LIMIT: u8 = 3;

/// Consecutive skipped presentations before the compositor re-probes the
/// screen. After a modeset the overlay can stop being scanned out.
const SKIP_STRIKE_LIMIT: u8 = 3;

/// After a window is resized its previous image stays on screen until the
/// client repaints at the new size, or this long has passed. The freshly named
/// pixmap of a resized window is blank until then, and compositing it can show
/// the wallpaper (or partially painted scanlines) through the window.
const RESIZE_REPAINT_GRACE: Duration = Duration::from_millis(150);

/// Advance of `CLOCK_BOOTTIME` beyond `CLOCK_MONOTONIC` that indicates the
/// machine suspended. `CLOCK_MONOTONIC` does not count suspend time on Linux,
/// while `CLOCK_BOOTTIME` does, so the divergence is a reliable resume signal
/// even when the server sends no RandR event or the wall clock was adjusted.
const RESUME_JUMP: Duration = Duration::from_secs(2);

/// While the compositor is active, wake at least this often so a resume is
/// noticed even when the server sends no RandR event and the user provides no
/// input. Without it the event loop blocks in `wait_for_event` and the stale
/// presentation path can stay latched after sleep.
const RESUME_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Frames are held back this long after a resume or a modeset. The driver is
/// still re-initialising the display then; presenting into it makes Present
/// refuse flips and fall back to copies, which tear.
const SETTLE_DELAY: Duration = Duration::from_millis(250);

/// How long one frame polls for the client-render barrier before it gives up
/// and tries again on the next wake-up.
///
/// Every poll is a synchronous `QueryFence` round trip, so this budget is a
/// direct CPU cost paid on every frame. One millisecond with 250 µs pauses is
/// ~4 round trips; the previous 3 ms / 100 µs pair was ~30 per frame, which is
/// ~180 ms of socket traffic per second at 60 Hz.
const BARRIER_SPIN: Duration = Duration::from_millis(1);

/// Pause between two polls of the barrier fence.
const BARRIER_POLL: Duration = Duration::from_micros(250);

/// Wake-up interval while a barrier is still outstanding.
const BARRIER_RETRY: Duration = Duration::from_millis(4);

/// A barrier outstanding for this long means the GPU or driver is not
/// finishing its work (typical right after deep sleep): restart the compositor.
const BARRIER_STALL: Duration = Duration::from_secs(2);

/// Backoff between self-restart attempts. A driver that is still coming back
/// after deep sleep must not be hammered, but recovery must stay automatic.
const RESTART_BACKOFF: [Duration; 5] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

fn restart_backoff(attempts: u8) -> Duration {
    let index = usize::from(attempts.saturating_sub(1)).min(RESTART_BACKOFF.len() - 1);
    RESTART_BACKOFF[index]
}

/// `(CLOCK_MONOTONIC, CLOCK_BOOTTIME)` right now. Only the BOOTTIME clock keeps
/// counting while the machine sleeps, and unlike the wall clock nobody can step
/// it (NTP, `date`, a timezone change), so the gap between the two is exactly
/// the time spent suspended.
fn clock_pair() -> (Duration, Duration) {
    use rustix::time::{clock_gettime, ClockId};
    let read = |id| {
        let ts = clock_gettime(id);
        Duration::new(
            u64::try_from(ts.tv_sec).unwrap_or(0),
            u32::try_from(ts.tv_nsec).unwrap_or(0),
        )
    };
    (read(ClockId::Monotonic), read(ClockId::Boottime))
}

/// Time spent suspended between two `clock_pair` readings.
fn suspended_between(prev: (Duration, Duration), now: (Duration, Duration)) -> Duration {
    let mono = now.0.saturating_sub(prev.0);
    let boot = now.1.saturating_sub(prev.1);
    boot.saturating_sub(mono)
}

/// Axis-aligned rectangle in root coordinates, stored as two corners so that
/// unions and clipping are plain min/max arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Area {
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
}

impl Area {
    fn new(x: i32, y: i32, w: u32, h: u32) -> Self {
        let w = i32::try_from(w).unwrap_or(i32::MAX);
        let h = i32::try_from(h).unwrap_or(i32::MAX);
        Self {
            x1: x,
            y1: y,
            x2: x.saturating_add(w),
            y2: y.saturating_add(h),
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
            x2: self.x2.max(other.x2),
            y2: self.y2.max(other.y2),
        }
    }

    fn intersects(self, other: Self) -> bool {
        self.x1 < other.x2 && other.x1 < self.x2 && self.y1 < other.y2 && other.y1 < self.y2
    }

    /// Clip to the screen. `None` when nothing visible remains.
    fn clamp(self, width: u16, height: u16) -> Option<Self> {
        let area = Self {
            x1: self.x1.max(0),
            y1: self.y1.max(0),
            x2: self.x2.min(i32::from(width)),
            y2: self.y2.min(i32::from(height)),
        };
        (area.x1 < area.x2 && area.y1 < area.y2).then_some(area)
    }

    fn covers(self, width: u16, height: u16) -> bool {
        self.x1 <= 0 && self.y1 <= 0 && self.x2 >= i32::from(width) && self.y2 >= i32::from(height)
    }

    /// Convert an already clamped area to an X rectangle.
    fn rectangle(self) -> Rectangle {
        Rectangle {
            x: i16::try_from(self.x1).unwrap_or(0),
            y: i16::try_from(self.y1).unwrap_or(0),
            width: u16::try_from(self.x2 - self.x1).unwrap_or(u16::MAX),
            height: u16::try_from(self.y2 - self.y1).unwrap_or(u16::MAX),
        }
    }
}

/// Record one damage object once per frame. A client can emit many
/// notifications for the same object before the next frame; the object only
/// needs to be subtracted once.
fn queue_damage(pending: &mut Vec<damage::Damage>, damage: damage::Damage) {
    if !pending.contains(&damage) {
        pending.push(damage);
    }
}

/// What the accumulated damage means for the next frame.
enum FrameDamage {
    /// Everything that changed is off-screen: nothing to present.
    OffScreen,
    /// Paint and copy exactly these rectangles.
    Region(Area, Vec<Rectangle>),
    /// No damage was recorded (a structural change set `dirty`): repaint all.
    Full,
}

/// Damage accumulated for one render target.
///
/// Flip mode alternates two back buffers. Each one is only current as of the
/// last frame that used it, so each needs its own list of what has changed
/// since. Sharing one list (and repainting the whole screen on every flip) was
/// correct but made a 10x10 clock update composite 1920x1080.
#[derive(Default)]
struct DamageState {
    /// False until this target has been painted in full at least once. A
    /// freshly created pixmap has no valid pixels, so damage reported before
    /// its first frame must not turn into a partial update.
    valid: bool,
    /// Bounding box of everything that changed since this target was drawn.
    area: Option<Area>,
    /// Precise rectangles, so a frame touches only what really changed.
    rects: Vec<Area>,
    /// Too many rectangles: fall back to the bounding box.
    overflow: bool,
}

impl DamageState {
    fn add(&mut self, area: Area) {
        if !self.valid {
            // Already due for a full paint; a partial region would leave the
            // rest of the untouched target undefined.
            return;
        }
        self.area = Some(match self.area {
            Some(current) => current.union(area),
            None => area,
        });
        if !self.overflow {
            self.rects.push(area);
            if self.rects.len() > MAX_DAMAGE_RECTS {
                self.overflow = true;
                self.rects.clear();
            }
        }
    }

    fn everything(&mut self, width: u16, height: u16) {
        let full = Area::new(0, 0, u32::from(width), u32::from(height));
        self.valid = true;
        self.area = Some(full);
        self.rects.clear();
        self.rects.push(full);
        self.overflow = false;
    }

    /// Consume this target's damage, clipped to the current screen.
    fn take(&mut self, width: u16, height: u16) -> FrameDamage {
        if !self.valid {
            self.valid = true;
            self.rects.clear();
            self.overflow = false;
            return FrameDamage::Full;
        }
        let Some(area) = self.area.take() else {
            self.rects.clear();
            self.overflow = false;
            return FrameDamage::Full;
        };
        let raw = std::mem::take(&mut self.rects);
        let overflow = std::mem::replace(&mut self.overflow, false);
        let Some(area) = area.clamp(width, height) else {
            return FrameDamage::OffScreen;
        };
        let mut rects = Vec::new();
        if !overflow {
            for candidate in raw {
                if let Some(clamped) = candidate.clamp(width, height) {
                    rects.push(clamped.rectangle());
                }
            }
        }
        if rects.is_empty() {
            rects.push(area.rectangle());
        }
        FrameDamage::Region(area, rects)
    }
}

/// How the compositor hands frames to Present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPolicy {
    /// Page flip while the driver allows it; fall back to damage-limited
    /// copies only after repeated refusals, and return to flips when the
    /// screen permits them again.
    Auto,
    /// Always request page flips.
    Flip,
    /// Always use damage-limited copies.
    DamageCopy,
}

impl PresentPolicy {
    fn from_env() -> Self {
        match std::env::var("DWM_PRESENT_MODE")
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref()
        {
            Ok("flip") => Self::Flip,
            Ok("damage-copy") | Ok("copy") => Self::DamageCopy,
            _ => Self::Auto,
        }
    }
}

/// Number of distinct active CRTC rectangles. Present can page-flip a window
/// only when it matches one CRTC exactly; the overlay spans the whole screen,
/// so more than one distinct rectangle means a flip is never possible.
fn distinct_crtc_boxes(boxes: &[(i16, i16, u16, u16)]) -> usize {
    let mut unique: Vec<(i16, i16, u16, u16)> = boxes.to_vec();
    unique.sort_unstable();
    unique.dedup();
    unique.len()
}

/// One full-screen render target. Present keeps the pixmap busy until the
/// server reports it idle.
struct Buffer {
    pixmap: Pixmap,
    picture: Picture,
    /// Screen-scoped Sync fence created on `pixmap`'s screen.
    fence: Fence,
    /// Serial of the frame currently using this buffer.
    serial: u32,
    in_use: bool,
}

/// The desktop background, sampled from the root background pixmap.
struct RootBackground {
    picture: Picture,
}

/// Cached state for one top-level window.
struct WindowEntry {
    pixmap: Option<Pixmap>,
    picture: Option<Picture>,
    format: Pictformat,
    depth: u8,
    /// Outer size (border included) of the pixmap behind `picture`.
    surface_w: u16,
    surface_h: u16,
    /// Set when the window was resized but its old image is still shown.
    stale_since: Option<Instant>,
    /// The client painted something after the resize.
    repainted: bool,
    x: i16,
    y: i16,
    w: u16,
    h: u16,
    bw: u16,
}

impl WindowEntry {
    fn outer_area(&self) -> Area {
        let border = u32::from(self.bw) * 2;
        Area::new(
            i32::from(self.x),
            i32::from(self.y),
            u32::from(self.w) + border,
            u32::from(self.h) + border,
        )
    }

    fn off_screen(&self, width: u16, height: u16) -> bool {
        let border = i32::from(self.bw) * 2;
        let w = i32::from(self.w) + border;
        let h = i32::from(self.h) + border;
        let x = i32::from(self.x);
        let y = i32::from(self.y);
        x + w <= 0 || y + h <= 0 || x >= i32::from(width) || y >= i32::from(height)
    }
}

pub struct Compositor {
    root: Window,
    screen_num: usize,
    depth: u8,
    width: u16,
    height: u16,
    overlay: Window,
    overlay_acquired: bool,
    selection_window: Window,
    redirected: bool,
    selection_owned: bool,
    active: bool,
    dirty: bool,
    sync_needed: bool,
    serial: u32,
    msc_ready: bool,
    pending_serial: Option<u32>,
    pending_since: Option<Instant>,
    hole_retries: u8,
    copy_fallback_warned: bool,
    copy_downgrades: u8,
    skip_strikes: u8,
    last_msc: u64,
    last_tick: Option<(Duration, Duration)>,
    hold_until: Option<Instant>,
    barrier_pending: Option<usize>,
    barrier_since: Option<Instant>,
    /// Disabled by an error rather than on purpose, so it must come back.
    failed: bool,
    /// Consecutive failed self-restarts, for the backoff.
    restart_attempts: u8,
    /// Earliest instant the next self-restart may be attempted.
    retry_at: Option<Instant>,
    force_copy: bool,
    policy: PresentPolicy,
    copy_mode: bool,
    copy_buffer: Option<usize>,
    xfixes: bool,
    fences: bool,
    damage: [DamageState; 2],
    pending_damage: Vec<damage::Damage>,
    top_level: HashMap<Window, Window>,
    pending_size: Option<(u16, u16)>,
    children: Vec<Window>,
    buffers: [Buffer; 2],
    root_background: Option<RootBackground>,
    root_damage: damage::Damage,
    damage_parts: Region,
    root_format: Pictformat,
    windows: HashMap<Window, WindowEntry>,
    watched: HashMap<Window, damage::Damage>,
    damage_index: HashMap<damage::Damage, Window>,
    visual_formats: HashMap<Visualid, Pictformat>,
    format_depths: HashMap<Pictformat, u8>,
    fallback_format: Pictformat,
    cm_atom: Atom,
    root_pixmap_atoms: Vec<Atom>,
}

impl Compositor {
    /// Start a compositor on `root`.
    pub fn new(conn: &RustConnection, root: Window, screen_num: usize) -> Result<Self> {
        for name in [
            composite::X11_EXTENSION_NAME,
            damage::X11_EXTENSION_NAME,
            render::X11_EXTENSION_NAME,
            shape::X11_EXTENSION_NAME,
            present_proto::X11_EXTENSION_NAME,
        ] {
            if !matches!(conn.extension_information(name), Ok(Some(_))) {
                return Err(anyhow!("{name} extension is unavailable"));
            }
        }

        let composite_version = conn.composite_query_version(0, 4)?.reply()?;
        if composite_version.major_version != 0 || composite_version.minor_version < 4 {
            return Err(anyhow!(
                "Composite {}.{} does not support manual overlay composition",
                composite_version.major_version,
                composite_version.minor_version
            ));
        }
        let _ = conn.render_query_version(0, 11)?.reply()?;
        let damage_version = conn.damage_query_version(1, 1)?.reply()?;
        if damage_version.major_version == 0 {
            return Err(anyhow!("Damage extension is too old"));
        }
        let present_version = conn.present_query_version(1, 0)?.reply()?;
        if present_version.major_version == 0 {
            return Err(anyhow!("Present extension is too old"));
        }

        let formats = conn.render_query_pict_formats()?.reply()?;
        let attrs = conn.get_window_attributes(root)?.reply()?;
        let geom = conn.get_geometry(root)?.reply()?;

        let mut visual_formats = HashMap::new();
        let mut format_depths = HashMap::new();
        let mut fallback_format = 0;
        if let Some(screen) = formats.screens.get(screen_num) {
            fallback_format = screen.fallback;
            for depth in &screen.depths {
                for visual in &depth.visuals {
                    visual_formats.insert(visual.visual, visual.format);
                }
            }
        }
        for format in &formats.formats {
            format_depths.insert(format.id, format.depth);
        }
        let root_format = visual_formats
            .get(&attrs.visual)
            .copied()
            .or_else(|| Some(fallback_format).filter(|&f| f != 0))
            .ok_or_else(|| anyhow!("no Render format for the root visual"))?;

        let cm_name = format!("_NET_WM_CM_S{screen_num}");
        let cm_atom = conn.intern_atom(false, cm_name.as_bytes())?.reply()?.atom;
        if conn.get_selection_owner(cm_atom)?.reply()?.owner != x11rb::NONE {
            return Err(anyhow!("another compositor is already running"));
        }

        let force_copy = env_flag("DWM_PRESENT_FORCE_COPY");

        let mut comp = Self {
            root,
            screen_num,
            depth: geom.depth,
            width: geom.width,
            height: geom.height,
            overlay: x11rb::NONE,
            overlay_acquired: false,
            selection_window: x11rb::NONE,
            redirected: false,
            selection_owned: false,
            active: false,
            dirty: true,
            sync_needed: true,
            serial: 0,
            msc_ready: false,
            pending_serial: None,
            pending_since: None,
            hole_retries: 0,
            copy_fallback_warned: false,
            copy_downgrades: 0,
            skip_strikes: 0,
            last_msc: 0,
            last_tick: None,
            hold_until: None,
            barrier_pending: None,
            barrier_since: None,
            failed: false,
            restart_attempts: 0,
            retry_at: None,
            force_copy,
            policy: PresentPolicy::from_env(),
            copy_mode: false,
            copy_buffer: None,
            xfixes: false,
            fences: false,
            damage: [DamageState::default(), DamageState::default()],
            pending_damage: Vec::new(),
            top_level: HashMap::new(),
            pending_size: None,
            children: Vec::new(),
            buffers: [
                Buffer {
                    pixmap: x11rb::NONE,
                    picture: x11rb::NONE,
                    fence: x11rb::NONE,
                    serial: 0,
                    in_use: false,
                },
                Buffer {
                    pixmap: x11rb::NONE,
                    picture: x11rb::NONE,
                    fence: x11rb::NONE,
                    serial: 0,
                    in_use: false,
                },
            ],
            root_background: None,
            root_damage: x11rb::NONE,
            damage_parts: x11rb::NONE,
            root_format,
            windows: HashMap::new(),
            watched: HashMap::new(),
            damage_index: HashMap::new(),
            visual_formats,
            format_depths,
            fallback_format,
            cm_atom,
            root_pixmap_atoms: Vec::new(),
        };

        match comp.init(conn) {
            Ok(()) => {
                comp.last_tick = Some(clock_pair());
                Ok(comp)
            }
            Err(err) => {
                comp.shutdown(conn);
                Err(err)
            }
        }
    }

    fn init(&mut self, conn: &RustConnection) -> Result<()> {
        // A re-init after a teardown must not accumulate duplicate atoms.
        self.root_pixmap_atoms.clear();
        for name in [b"_XROOTPMAP_ID".as_slice(), b"ESETROOT_PMAP_ID".as_slice()] {
            let atom = conn.intern_atom(false, name)?.reply()?.atom;
            self.root_pixmap_atoms.push(atom);
        }

        self.overlay = conn
            .composite_get_overlay_window(self.root)?
            .reply()?
            .overlay_win;
        self.overlay_acquired = true;

        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            self.overlay,
            0,
            0,
            &[],
        )?
        .check()?;
        conn.change_window_attributes(
            self.overlay,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::EXPOSURE),
        )?
        .check()?;
        conn.map_window(self.overlay)?;

        let selection_window = conn.generate_id()?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            selection_window,
            self.root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new().override_redirect(1),
        )?
        .check()?;
        self.selection_window = selection_window;
        conn.set_selection_owner(selection_window, self.cm_atom, x11rb::CURRENT_TIME)?;
        self.selection_owned = true;
        if conn.get_selection_owner(self.cm_atom)?.reply()?.owner != selection_window {
            return Err(anyhow!("another compositor took the screen selection"));
        }

        self.xfixes = matches!(
            conn.extension_information(x11rb::protocol::xfixes::X11_EXTENSION_NAME),
            Ok(Some(_))
        ) && conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some();
        if self.xfixes {
            let parts = conn.generate_id()?;
            if conn.xfixes_create_region(parts, &[])?.check().is_ok() {
                self.damage_parts = parts;
            }
        }

        self.fences = matches!(
            conn.extension_information(sync::X11_EXTENSION_NAME),
            Ok(Some(_))
        ) && conn
            .sync_initialize(3, 1)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .is_some_and(|reply| {
                reply.major_version > 3 || (reply.major_version == 3 && reply.minor_version >= 1)
            });
        if self.fences {
            tracing::info!("X Sync screen-render barriers enabled");
        } else {
            tracing::info!("X Sync fences unavailable; output frames use a readback barrier");
        }

        self.choose_present_mode(conn);
        self.load_root_background(conn);
        self.create_buffers(conn)?;

        let root_damage = conn.generate_id()?;
        conn.damage_create(root_damage, self.root, ReportLevel::NON_EMPTY)?
            .check()?;
        self.root_damage = root_damage;

        let event_id = conn.generate_id()?;
        conn.present_select_input(
            event_id,
            self.overlay,
            PresentEventMask::COMPLETE_NOTIFY | PresentEventMask::IDLE_NOTIFY,
        )?
        .check()?;
        conn.present_notify_msc(self.overlay, 0, 0, 0, 0)?.check()?;

        if self.force_copy {
            tracing::info!("Present copy mode forced by DWM_PRESENT_FORCE_COPY");
        }

        conn.composite_redirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = true;
        self.active = true;
        self.dirty = true;
        self.sync_needed = true;
        Ok(())
    }

    fn create_buffers(&mut self, conn: &RustConnection) -> Result<()> {
        self.copy_buffer = None;
        self.barrier_pending = None;
        self.barrier_since = None;
        for buffer in &mut self.buffers {
            if buffer.fence != x11rb::NONE {
                let _ = conn.sync_destroy_fence(buffer.fence);
                buffer.fence = x11rb::NONE;
            }
            if buffer.picture != x11rb::NONE {
                let _ = conn.render_free_picture(buffer.picture);
                buffer.picture = x11rb::NONE;
            }
            if buffer.pixmap != x11rb::NONE {
                let _ = conn.free_pixmap(buffer.pixmap);
                buffer.pixmap = x11rb::NONE;
            }
            buffer.in_use = false;
            buffer.serial = 0;

            let pixmap = conn.generate_id()?;
            conn.create_pixmap(self.depth, pixmap, self.root, self.width, self.height)?
                .check()?;

            let picture = conn.generate_id()?;
            if let Err(err) = conn
                .render_create_picture(picture, pixmap, self.root_format, &CreatePictureAux::new())?
                .check()
            {
                let _ = conn.free_pixmap(pixmap);
                return Err(err.into());
            }

            // Start triggered so the first frame can legally ResetFence.
            let mut fence = x11rb::NONE;
            if self.fences {
                if let Ok(id) = conn.generate_id() {
                    let created = conn
                        .sync_create_fence(pixmap, id, true)
                        .map(|cookie| cookie.check().is_ok())
                        .unwrap_or(false);
                    if created {
                        fence = id;
                    }
                }
            }

            buffer.pixmap = pixmap;
            buffer.picture = picture;
            buffer.fence = fence;
        }
        for state in &mut self.damage {
            *state = DamageState::default();
        }
        self.dirty = true;
        Ok(())
    }

    fn load_root_background(&mut self, conn: &RustConnection) {
        self.release_root_background(conn);
        let Some(pixmap) = self.root_background_pixmap(conn) else {
            return;
        };
        let Ok(cookie) = conn.get_geometry(pixmap) else {
            return;
        };
        let Ok(geom) = cookie.reply() else {
            return;
        };
        let Some(format) = self.format_for_depth(geom.depth) else {
            return;
        };
        let Ok(picture) = conn.generate_id() else {
            return;
        };
        let aux = CreatePictureAux::new().repeat(Repeat::NORMAL);
        let Ok(cookie) = conn.render_create_picture(picture, pixmap, format, &aux) else {
            return;
        };
        if cookie.check().is_err() {
            return;
        }
        self.root_background = Some(RootBackground { picture });
    }

    fn root_background_pixmap(&self, conn: &RustConnection) -> Option<Pixmap> {
        for &atom in &self.root_pixmap_atoms {
            let Ok(cookie) = conn.get_property(false, self.root, atom, AtomEnum::PIXMAP, 0, 1)
            else {
                continue;
            };
            let Ok(reply) = cookie.reply() else {
                continue;
            };
            if reply.format != 32 {
                continue;
            }
            if let Some(pixmap) = reply.value32().and_then(|mut values| values.next()) {
                if pixmap != x11rb::NONE {
                    return Some(pixmap);
                }
            }
        }
        None
    }

    fn format_for_depth(&self, depth: u8) -> Option<Pictformat> {
        if self.format_depths.get(&self.root_format) == Some(&depth) {
            return Some(self.root_format);
        }
        self.format_depths
            .iter()
            .find(|(_, format_depth)| **format_depth == depth)
            .map(|(format, _)| *format)
    }

    fn release_root_background(&mut self, conn: &RustConnection) {
        if let Some(background) = self.root_background.take() {
            let _ = conn.render_free_picture(background.picture);
        }
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn choose_present_mode(&mut self, conn: &RustConnection) {
        match self.policy {
            PresentPolicy::Flip => {
                if self.copy_mode {
                    self.exit_copy_mode("DWM_PRESENT_MODE requests page flips");
                }
            }
            PresentPolicy::DamageCopy => self.enter_copy_mode("DWM_PRESENT_MODE requested it"),
            PresentPolicy::Auto => {
                let spans_crtcs = active_crtc_boxes(conn, self.root)
                    .is_some_and(|boxes| distinct_crtc_boxes(&boxes) > 1);
                if spans_crtcs {
                    self.enter_copy_mode("the screen spans several CRTCs, so a flip is impossible");
                } else if self.copy_mode && self.copy_downgrades < COPY_DOWNGRADE_LIMIT {
                    self.exit_copy_mode("a single CRTC is active and page flips are available");
                }
            }
        }
    }

    fn enter_copy_mode(&mut self, reason: &str) {
        if self.copy_mode {
            return;
        }
        self.copy_mode = true;
        self.copy_buffer = None;
        self.damage_everything();
        tracing::info!("Present damage-limited copy mode enabled: {reason}");
    }

    fn exit_copy_mode(&mut self, reason: &str) {
        if !self.copy_mode {
            return;
        }
        self.copy_mode = false;
        self.copy_buffer = None;
        self.damage_everything();
        tracing::info!("Present page-flip mode restored: {reason}");
    }

    /// Re-probe the screen after a modeset or an explicit refresh, without
    /// tearing the compositor down.
    pub fn revalidate(&mut self, conn: &RustConnection) {
        if !self.active {
            return;
        }
        self.copy_downgrades = 0;
        self.skip_strikes = 0;
        self.copy_fallback_warned = false;
        self.last_msc = 0;
        self.copy_buffer = None;
        self.choose_present_mode(conn);
        self.sync_needed = true;
        self.damage_everything();
        let _ = conn.present_notify_msc(self.overlay, 0, 0, 0, 0);
        tracing::debug!("compositor revalidated");
    }

    /// Tear everything down and build it again, in place.
    ///
    /// This is the deep-sleep repair. The overlay, the Present event context,
    /// the damage objects and the selection ownership are all invalid after a
    /// resume, so re-creating buffers is not enough. Doing it here rather than
    /// asking the window manager to poll `needs_restart()` is what makes the
    /// recovery actually happen.
    fn restart_now(&mut self, conn: &RustConnection) -> bool {
        self.shutdown(conn);
        self.failed = false;
        match self.init(conn) {
            Ok(()) => {
                // Re-base the suspend detector, otherwise the gap that caused
                // this restart is still visible and would loop forever.
                self.last_tick = Some(clock_pair());
                self.restart_attempts = 0;
                self.retry_at = None;
                present::set_compositor_active(true);
                tracing::info!("compositor restarted in place");
                true
            }
            Err(err) => {
                self.shutdown(conn);
                self.failed = true;
                self.restart_attempts = self.restart_attempts.saturating_add(1);
                let delay = restart_backoff(self.restart_attempts);
                self.retry_at = Some(Instant::now() + delay);
                present::set_compositor_active(false);
                tracing::warn!(
                    "compositor restart failed ({err:#}); retrying in {}s",
                    delay.as_secs_f32()
                );
                false
            }
        }
    }

    fn add_damage(&mut self, area: Area) {
        for state in &mut self.damage {
            state.add(area);
        }
        self.dirty = true;
    }

    fn damage_everything(&mut self) {
        for state in &mut self.damage {
            state.everything(self.width, self.height);
        }
        self.dirty = true;
    }

    fn damage_window(&mut self, window: Window) {
        match self.windows.get(&window).map(WindowEntry::outer_area) {
            Some(area) => self.add_damage(area),
            None => self.damage_everything(),
        }
    }

    fn top_level_of(&self, window: Window) -> Option<Window> {
        if self.windows.contains_key(&window) {
            Some(window)
        } else {
            self.top_level.get(&window).copied()
        }
    }

    fn damage_is_visible(&self, damage: damage::Damage) -> bool {
        if damage == self.root_damage {
            return true;
        }
        let Some(&window) = self.damage_index.get(&damage) else {
            return false;
        };
        self.top_level_of(window)
            .and_then(|top| self.windows.get(&top))
            .is_some_and(|entry| !entry.off_screen(self.width, self.height))
    }

    /// Re-arm the damage watches and fold everything reported since the last
    /// drain into the frame damage, once per object per frame.
    fn drain_pending_damage(&mut self, conn: &RustConnection) {
        if self.pending_damage.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_damage);
        for damage in pending {
            if damage == self.root_damage {
                let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
                self.damage_everything();
                continue;
            }
            let Some(&window) = self.damage_index.get(&damage) else {
                continue;
            };
            if !self.damage_is_visible(damage) {
                let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
                continue;
            }
            let exact = if self.copy_mode && self.damage_parts != x11rb::NONE {
                self.subtract_damage(conn, damage)
            } else {
                None
            };
            if let Some(rects) = exact.filter(|rects| !rects.is_empty()) {
                for rect in rects {
                    self.record_damage(damage, rect);
                }
                continue;
            }
            let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
            match self.top_level_of(window) {
                Some(top) => self.damage_window(top),
                None => self.damage_everything(),
            }
        }
    }

    pub fn mark_window_dirty(&mut self, window: Window) {
        if self.active {
            self.damage_window(window);
        }
    }

    fn make_update_region(
        &self,
        conn: &RustConnection,
        rects: &[Rectangle],
        covers_full: bool,
    ) -> Region {
        if !self.xfixes || covers_full {
            return x11rb::NONE;
        }
        let Ok(id) = conn.generate_id() else {
            return x11rb::NONE;
        };
        match conn.xfixes_create_region(id, rects) {
            Ok(_) => id,
            Err(_) => x11rb::NONE,
        }
    }

    pub fn ready(&self) -> bool {
        self.active
            && self.msc_ready
            && self.pending_serial.is_none()
            && if let Some(index) = self.copy_buffer.filter(|_| self.copy_mode) {
                !self.buffers[index].in_use
            } else {
                self.buffers.iter().any(|buffer| !buffer.in_use)
            }
    }

    pub fn mark_dirty(&mut self) {
        if self.active {
            self.damage_everything();
        }
    }

    pub fn move_window(&mut self, window: Window, x: i32, y: i32) {
        if !self.active {
            return;
        }
        if let Some(entry) = self.windows.get_mut(&window) {
            let old = entry.outer_area();
            entry.x = x.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            entry.y = y.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            let new = entry.outer_area();
            self.add_damage(old.union(new));
        }
        self.dirty = true;
    }

    pub fn resize_window(
        &mut self,
        _conn: &RustConnection,
        window: Window,
        w: u16,
        h: u16,
        bw: u16,
    ) {
        if !self.active {
            return;
        }
        if let Some(entry) = self.windows.get_mut(&window) {
            if entry.w != w || entry.h != h || entry.bw != bw {
                let old = entry.outer_area();
                entry.w = w;
                entry.h = h;
                entry.bw = bw;
                mark_resized(entry);
                let new = entry.outer_area();
                self.add_damage(old.union(new));
            }
        }
        self.dirty = true;
    }

    fn settle(&mut self) {
        self.hold_until = Some(Instant::now() + SETTLE_DELAY);
    }

    /// Stop after an error and schedule an automatic retry.
    fn fail(&mut self, conn: &RustConnection, err: &anyhow::Error) {
        tracing::warn!("compositor disabled after an error: {err:#}");
        self.shutdown(conn);
        self.failed = true;
        self.restart_attempts = self.restart_attempts.saturating_add(1);
        let delay = restart_backoff(self.restart_attempts);
        self.retry_at = Some(Instant::now() + delay);
        present::set_compositor_active(false);
    }

    /// True when the compositor stopped because of an error and is waiting for
    /// its next automatic retry. The window manager may still call
    /// `start_compositor()`; both paths are safe.
    pub fn needs_restart(&self) -> bool {
        !self.active && self.failed
    }

    /// Earliest time `present_if_dirty` must run even if no X event comes.
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.active {
            // An inactive-but-failed compositor still needs a wake-up, or the
            // automatic retry would only happen on the next user input.
            return if self.failed { self.retry_at } else { None };
        }
        let watchdog = self
            .pending_since
            .map(|since| since + PENDING_FRAME_TIMEOUT);
        let resume_check = Some(Instant::now() + RESUME_CHECK_INTERVAL);
        let barrier = self.barrier_pending.map(|_| Instant::now() + BARRIER_RETRY);
        [self.hold_until, watchdog, resume_check, barrier]
            .into_iter()
            .flatten()
            .min()
    }

    /// Detect a resume from suspend and repair the compositor immediately.
    fn check_for_resume(&mut self, conn: &RustConnection) {
        let now = clock_pair();
        let resumed = self
            .last_tick
            .is_some_and(|prev| suspended_between(prev, now) > RESUME_JUMP);
        self.last_tick = Some(now);
        if resumed {
            tracing::info!("resume from suspend detected; restarting the compositor");
            self.restart_now(conn);
        }
    }

    pub fn observe(&mut self, conn: &RustConnection, event: &Event) {
        if !self.active {
            return;
        }
        match event {
            Event::DamageNotify(e) => {
                if e.damage == self.root_damage || self.damage_index.contains_key(&e.damage) {
                    if let Some(&window) = self.damage_index.get(&e.damage) {
                        if let Some(entry) = self
                            .top_level_of(window)
                            .and_then(|top| self.windows.get_mut(&top))
                        {
                            entry.repainted = true;
                        }
                    }
                    if self.damage_is_visible(e.damage) {
                        self.dirty = true;
                    }
                    queue_damage(&mut self.pending_damage, e.damage);
                }
            }
            Event::PresentCompleteNotify(e) => {
                if e.serial == 0 {
                    self.msc_ready = true;
                } else {
                    if e.kind == present_proto::CompleteKind::PIXMAP {
                        match e.mode {
                            present_proto::CompleteMode::FLIP => {
                                self.copy_downgrades = 0;
                                self.skip_strikes = 0;
                            }
                            present_proto::CompleteMode::COPY
                            | present_proto::CompleteMode::SUBOPTIMAL_COPY => {
                                self.skip_strikes = 0;
                                if !self.force_copy && !self.copy_mode {
                                    self.copy_downgrades =
                                        self.copy_downgrades.saturating_add(1);
                                    if self.policy == PresentPolicy::Auto
                                        && self.copy_downgrades >= COPY_DOWNGRADE_LIMIT
                                    {
                                        self.enter_copy_mode(
                                            "the driver repeatedly refused a page flip",
                                        );
                                    } else if !self.copy_fallback_warned {
                                        self.copy_fallback_warned = true;
                                        tracing::warn!(
                                            mode = ?e.mode,
                                            "Present could not flip this frame; retrying flips"
                                        );
                                    }
                                }
                            }
                            present_proto::CompleteMode::SKIP => {
                                self.damage_everything();
                                self.skip_strikes = self.skip_strikes.saturating_add(1);
                                if self.skip_strikes >= SKIP_STRIKE_LIMIT {
                                    tracing::warn!(
                                        "Present keeps skipping frames; re-probing the screen"
                                    );
                                    self.revalidate(conn);
                                }
                            }
                            _ => {}
                        }
                        tracing::debug!(
                            serial = e.serial,
                            msc = e.msc,
                            mode = ?e.mode,
                            "Present frame completed"
                        );
                        if self.last_msc != 0 && e.msc < self.last_msc {
                            tracing::info!("presentation clock reset; re-probing the screen");
                            self.revalidate(conn);
                        } else {
                            self.last_msc = e.msc;
                        }
                    }
                    if self.pending_serial == Some(e.serial) {
                        self.pending_serial = None;
                        self.pending_since = None;
                    }
                }
                // Never clear `buffer.in_use` here: only IdleNotify proves the
                // server stopped reading the source pixmap.
            }
            Event::PresentIdleNotify(e) => {
                for buffer in &mut self.buffers {
                    if buffer.pixmap == e.pixmap {
                        buffer.in_use = false;
                    }
                }
            }
            Event::ConfigureNotify(e) => {
                if event.sent_event() {
                    return;
                }
                if e.window == self.root {
                    self.pending_size = Some((e.width, e.height));
                    self.settle();
                    self.revalidate(conn);
                    return;
                }
                if e.window == self.overlay {
                    return;
                }
                let tracked = self.windows.contains_key(&e.window);
                if tracked {
                    self.damage_window(e.window);
                }
                if let Some(entry) = self.windows.get_mut(&e.window) {
                    let resized =
                        entry.w != e.width || entry.h != e.height || entry.bw != e.border_width;
                    entry.x = e.x;
                    entry.y = e.y;
                    entry.w = e.width;
                    entry.h = e.height;
                    entry.bw = e.border_width;
                    if resized {
                        mark_resized(entry);
                    }
                }
                if tracked {
                    self.restack_child(e.window, e.above_sibling);
                    self.damage_window(e.window);
                }
                self.dirty = true;
            }
            Event::MapNotify(e) => {
                if e.window != self.overlay {
                    self.sync_needed = true;
                    self.damage_everything();
                }
            }
            Event::UnmapNotify(e) => {
                if e.window != self.overlay {
                    self.damage_window(e.window);
                    self.remove_window(conn, e.window);
                    self.children.retain(|&window| window != e.window);
                    self.dirty = true;
                }
            }
            Event::DestroyNotify(e) => {
                if e.window != self.overlay {
                    self.damage_window(e.window);
                    self.remove_window(conn, e.window);
                    self.remove_watched(conn, e.window);
                    self.children.retain(|&window| window != e.window);
                    self.dirty = true;
                }
            }
            Event::CreateNotify(_) | Event::ReparentNotify(_) => {
                self.sync_needed = true;
                self.damage_everything();
            }
            Event::Expose(e) => {
                if e.window == self.overlay {
                    self.damage_everything();
                }
            }
            Event::PropertyNotify(e) => {
                if e.window == self.root && self.root_pixmap_atoms.contains(&e.atom) {
                    self.load_root_background(conn);
                    self.damage_everything();
                }
            }
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.settle();
                self.revalidate(conn);
            }
            Event::SelectionClear(e) if e.selection == self.cm_atom => {
                let owner = conn
                    .get_selection_owner(self.cm_atom)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .map(|reply| reply.owner)
                    .unwrap_or(x11rb::NONE);
                if owner == x11rb::NONE || owner == self.selection_window {
                    self.fail(conn, &anyhow!("compositor selection was lost"));
                } else {
                    tracing::warn!("another compositor took over; disabling the built-in one");
                    self.shutdown(conn);
                    self.failed = false;
                    self.retry_at = None;
                    present::set_compositor_active(false);
                }
            }
            _ => {}
        }
    }

    fn subtract_damage(
        &self,
        conn: &RustConnection,
        damage: damage::Damage,
    ) -> Option<Vec<Rectangle>> {
        if self.copy_mode && self.damage_parts != x11rb::NONE && damage != self.root_damage {
            if conn
                .damage_subtract(damage, x11rb::NONE, self.damage_parts)
                .is_ok()
            {
                return conn
                    .xfixes_fetch_region(self.damage_parts)
                    .ok()
                    .and_then(|cookie| cookie.reply().ok())
                    .map(|reply| reply.rectangles);
            }
            return None;
        }
        let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
        None
    }

    fn record_damage(&mut self, damage: damage::Damage, area: Rectangle) {
        let Some(&window) = self.damage_index.get(&damage) else {
            self.damage_everything();
            return;
        };
        let top = self.top_level_of(window);
        if let Some(entry) = top.and_then(|top| self.windows.get_mut(&top)) {
            entry.repainted = true;
        }
        if let Some(entry) = self.windows.get(&window) {
            let origin_x = i32::from(entry.x) + i32::from(entry.bw);
            let origin_y = i32::from(entry.y) + i32::from(entry.bw);
            let area = Area::new(
                origin_x + i32::from(area.x),
                origin_y + i32::from(area.y),
                u32::from(area.width),
                u32::from(area.height),
            );
            self.add_damage(area);
        } else if let Some(top) = top {
            self.damage_window(top);
        } else {
            self.damage_everything();
        }
    }

    fn restack_child(&mut self, window: Window, above: Window) {
        let Some(position) = self.children.iter().position(|&child| child == window) else {
            self.sync_needed = true;
            return;
        };
        let target = if above == x11rb::NONE {
            0
        } else {
            let Some(above_position) = self.children.iter().position(|&child| child == above)
            else {
                self.sync_needed = true;
                return;
            };
            above_position + 1
        };
        let window = self.children.remove(position);
        let target = if position < target { target - 1 } else { target };
        self.children
            .insert(target.min(self.children.len()), window);
    }

    /// Poll the client-render barrier of `idx`. Reset and trigger happen once
    /// per barrier: ResetFence on a fence that has not signalled yet is a Match
    /// error.
    fn client_barrier(&mut self, conn: &RustConnection, idx: usize) -> Result<bool> {
        let fence = self.buffers[idx].fence;
        if self.barrier_pending != Some(idx) {
            conn.sync_reset_fence(fence)?;
            conn.sync_trigger_fence(fence)?;
        }
        let started = Instant::now();
        loop {
            if conn.sync_query_fence(fence)?.reply()?.triggered {
                self.barrier_pending = None;
                self.barrier_since = None;
                return Ok(true);
            }
            if started.elapsed() >= BARRIER_SPIN {
                break;
            }
            std::thread::sleep(BARRIER_POLL);
        }
        self.barrier_pending = Some(idx);
        let since = *self.barrier_since.get_or_insert_with(Instant::now);
        if since.elapsed() > BARRIER_STALL {
            return Err(anyhow!(
                "the screen did not finish rendering for {BARRIER_STALL:?}; restarting"
            ));
        }
        Ok(false)
    }

    /// Render and present a frame if one is pending and a buffer is free.
    ///
    /// Also the only place that can notice a resume or retry a failed
    /// compositor, so it runs those checks before the `dirty` test.
    pub fn present_if_dirty(&mut self, conn: &RustConnection) {
        // Automatic recovery. Without this the compositor stayed inactive
        // after deep sleep until dwm-rs was restarted by hand.
        if !self.active {
            if self.failed && self.retry_at.is_some_and(|at| Instant::now() >= at) {
                self.retry_at = None;
                self.restart_now(conn);
            }
            return;
        }

        self.check_for_resume(conn);
        if !self.active {
            return;
        }

        if let Some(until) = self.hold_until {
            if Instant::now() < until {
                return;
            }
            self.hold_until = None;
            self.dirty = true;
        }

        if let Some(since) = self.pending_since {
            if since.elapsed() > PENDING_FRAME_TIMEOUT {
                tracing::warn!("Present did not complete a frame in 2 s; releasing the slot");
                self.pending_serial = None;
                self.pending_since = None;
                self.damage_everything();
            }
        }

        if self.pending_serial.is_some() && self.dirty {
            return;
        }
        self.drain_pending_damage(conn);
        if !self.dirty || self.pending_serial.is_some() {
            return;
        }
        if let Err(err) = self.render(conn) {
            self.fail(conn, &err);
        }
    }

    fn render(&mut self, conn: &RustConnection) -> Result<()> {
        if !self.msc_ready || self.pending_serial.is_some() {
            return Ok(());
        }
        if let Some((width, height)) = self.pending_size {
            if width != self.width || height != self.height {
                if self.buffers.iter().any(|buffer| buffer.in_use) {
                    self.dirty = true;
                    return Ok(());
                }
                self.width = width;
                self.height = height;
                self.create_buffers(conn)?;
                self.damage_everything();
            }
            self.pending_size = None;
        }

        let buffer_idx = if self.copy_mode {
            match self.copy_buffer {
                Some(index) => (!self.buffers[index].in_use).then_some(index),
                None => {
                    let free = self.buffers.iter().position(|buffer| !buffer.in_use);
                    self.copy_buffer = free;
                    free
                }
            }
        } else {
            self.buffers.iter().position(|buffer| !buffer.in_use)
        };
        let buffer_idx = self.barrier_pending.or(buffer_idx);
        let Some(buffer_idx) = buffer_idx else {
            return Ok(());
        };

        let wait_fence = self.buffers[buffer_idx].fence;
        if wait_fence != x11rb::NONE && !self.client_barrier(conn, buffer_idx)? {
            self.dirty = true;
            return Ok(());
        }

        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        let (region, rects) = match self.damage[buffer_idx].take(self.width, self.height) {
            FrameDamage::OffScreen => {
                self.dirty = false;
                return Ok(());
            }
            FrameDamage::Region(area, rects) => (area, rects),
            FrameDamage::Full => (full, vec![full.rectangle()]),
        };

        if self.sync_needed {
            self.sync_needed = false;
            self.sync_tree(conn)?;
        }

        let children = &self.children;
        let windows = &mut self.windows;
        let buffer_picture = self.buffers[buffer_idx].picture;
        conn.render_set_picture_clip_rectangles(buffer_picture, 0, 0, &rects)?;

        match &self.root_background {
            Some(background) => {
                for rect in &rects {
                    conn.render_composite(
                        PictOp::SRC,
                        background.picture,
                        x11rb::NONE,
                        buffer_picture,
                        rect.x,
                        rect.y,
                        0,
                        0,
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                    )?;
                }
            }
            None => {
                conn.render_fill_rectangles(
                    PictOp::SRC,
                    buffer_picture,
                    Color {
                        red: 0,
                        green: 0,
                        blue: 0,
                        alpha: u16::MAX,
                    },
                    &rects,
                )?;
            }
        }

        let mut missing_surface = false;
        let mut waiting_for_repaint = false;
        let mut stale_areas: Vec<Area> = Vec::new();
        for &window in children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            let Some(entry) = windows.get_mut(&window) else {
                continue;
            };
            if !region.intersects(entry.outer_area()) {
                continue;
            }
            if entry.stale_since.is_some() {
                let settled = entry.repainted
                    || entry
                        .stale_since
                        .is_some_and(|since| since.elapsed() >= RESIZE_REPAINT_GRACE);
                if settled {
                    release_surface(conn, entry);
                } else {
                    waiting_for_repaint = true;
                    stale_areas.push(entry.outer_area());
                }
            }
            if entry.picture.is_none() && create_surface(conn, window, entry).is_err() {
                missing_surface = true;
                continue;
            }
            let Some(picture) = entry.picture else {
                continue;
            };
            let outer_w = u32::from(entry.w).saturating_add(u32::from(entry.bw) * 2);
            let outer_h = u32::from(entry.h).saturating_add(u32::from(entry.bw) * 2);
            let width = entry.surface_w.min(outer_w.min(u32::from(u16::MAX)) as u16);
            let height = entry.surface_h.min(outer_h.min(u32::from(u16::MAX)) as u16);
            if width == 0 || height == 0 {
                continue;
            }
            let op = if entry.depth == 32 {
                PictOp::OVER
            } else {
                PictOp::SRC
            };
            conn.render_composite(
                op,
                picture,
                x11rb::NONE,
                buffer_picture,
                0,
                0,
                0,
                0,
                entry.x,
                entry.y,
                width,
                height,
            )?;
        }

        if missing_surface && self.hole_retries < MAX_HOLE_RETRIES {
            self.hole_retries = self.hole_retries.saturating_add(1);
            self.sync_needed = true;
            self.dirty = true;
            self.add_damage(region);
            return Ok(());
        }

        if wait_fence != x11rb::NONE {
            conn.sync_reset_fence(wait_fence)?;
            conn.sync_trigger_fence(wait_fence)?;
        } else {
            let _reply = conn
                .get_image(
                    ImageFormat::Z_PIXMAP,
                    self.buffers[buffer_idx].pixmap,
                    i16::try_from(self.width.saturating_sub(1)).unwrap_or(0),
                    i16::try_from(self.height.saturating_sub(1)).unwrap_or(0),
                    1,
                    1,
                    !0,
                )?
                .reply()?;
        }

        self.serial = self.serial.wrapping_add(1).max(1);
        let options = if self.force_copy || self.copy_mode {
            PRESENT_OPTION_COPY
        } else {
            0
        };
        let covers_full = region.covers(self.width, self.height);
        let update = if self.copy_mode {
            self.make_update_region(conn, &rects, covers_full)
        } else {
            x11rb::NONE
        };

        conn.present_pixmap(
            self.overlay,
            self.buffers[buffer_idx].pixmap,
            self.serial,
            x11rb::NONE,
            update,
            0,
            0,
            x11rb::NONE,
            wait_fence,
            x11rb::NONE,
            options,
            0,
            0,
            0,
            &[],
        )?
        .check()?;

        if update != x11rb::NONE {
            let _ = conn.xfixes_destroy_region(update);
        }

        self.pending_serial = Some(self.serial);
        self.pending_since = Some(Instant::now());
        self.hole_retries = 0;
        self.buffers[buffer_idx].serial = self.serial;
        self.buffers[buffer_idx].in_use = true;
        self.dirty = missing_surface || waiting_for_repaint;
        for area in stale_areas {
            self.add_damage(area);
        }
        if missing_surface && self.copy_mode {
            self.add_damage(region);
        }
        Ok(())
    }

    fn sync_tree(&mut self, conn: &RustConnection) -> Result<()> {
        let root_children = conn.query_tree(self.root)?.reply()?.children;
        let mut visited: HashSet<Window> = HashSet::new();
        visited.insert(self.root);
        let mut stack = Vec::new();

        for &window in &root_children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            visited.insert(window);
            self.ensure_watched(conn, window);
            if !self.windows.contains_key(&window) {
                if let Some(entry) = make_entry(
                    conn,
                    window,
                    &self.visual_formats,
                    &self.format_depths,
                    self.fallback_format,
                ) {
                    self.windows.insert(window, entry);
                }
            }
            stack.push((window, window));
        }

        while let Some((parent, top)) = stack.pop() {
            let Ok(cookie) = conn.query_tree(parent) else {
                continue;
            };
            let Ok(reply) = cookie.reply() else {
                continue;
            };
            for window in reply.children {
                if window == self.overlay || window == self.selection_window {
                    continue;
                }
                if visited.insert(window) {
                    self.ensure_watched(conn, window);
                    self.top_level.insert(window, top);
                    stack.push((window, top));
                }
            }
        }

        let gone: Vec<Window> = self
            .watched
            .keys()
            .filter(|window| !visited.contains(*window))
            .copied()
            .collect();
        for window in gone {
            self.remove_watched(conn, window);
        }

        let live: HashSet<Window> = root_children.iter().copied().collect();
        let stale: Vec<Window> = self
            .windows
            .keys()
            .filter(|window| !live.contains(*window))
            .copied()
            .collect();
        for window in stale {
            self.remove_window(conn, window);
        }

        self.children = root_children;
        Ok(())
    }

    fn ensure_watched(&mut self, conn: &RustConnection, window: Window) {
        if self.watched.contains_key(&window) {
            return;
        }
        let Ok(cookie) = conn.get_window_attributes(window) else {
            return;
        };
        let Ok(attrs) = cookie.reply() else {
            return;
        };
        if attrs.class == WindowClass::INPUT_ONLY {
            return;
        }
        let mask = attrs.your_event_mask | EventMask::SUBSTRUCTURE_NOTIFY;
        if mask != attrs.your_event_mask {
            let _ = conn.change_window_attributes(
                window,
                &ChangeWindowAttributesAux::new().event_mask(mask),
            );
        }
        let Ok(damage) = conn.generate_id() else {
            return;
        };
        if conn
            .damage_create(damage, window, ReportLevel::NON_EMPTY)
            .is_err()
        {
            return;
        }
        self.damage_index.insert(damage, window);
        self.watched.insert(window, damage);
    }

    fn remove_watched(&mut self, conn: &RustConnection, window: Window) {
        let Some(damage) = self.watched.remove(&window) else {
            return;
        };
        self.damage_index.remove(&damage);
        self.pending_damage.retain(|pending| *pending != damage);
        self.top_level.remove(&window);
        let _ = conn.damage_destroy(damage);
    }

    fn remove_window(&mut self, conn: &RustConnection, window: Window) {
        let Some(entry) = self.windows.remove(&window) else {
            return;
        };
        if let Some(picture) = entry.picture {
            let _ = conn.render_free_picture(picture);
        }
        if let Some(pixmap) = entry.pixmap {
            let _ = conn.free_pixmap(pixmap);
        }
    }

    /// Stop redirecting and release every X resource. Idempotent, and leaves
    /// the object ready for a fresh `init()`.
    pub fn shutdown(&mut self, conn: &RustConnection) {
        self.active = false;
        self.pending_damage.clear();
        if self.redirected {
            let _ = conn.composite_unredirect_subwindows(self.root, Redirect::MANUAL);
            self.redirected = false;
        }

        let windows: Vec<Window> = self.windows.keys().copied().collect();
        for window in windows {
            self.remove_window(conn, window);
        }
        let watched: Vec<Window> = self.watched.keys().copied().collect();
        for window in watched {
            self.remove_watched(conn, window);
        }

        if self.damage_parts != x11rb::NONE {
            let _ = conn.xfixes_destroy_region(self.damage_parts);
            self.damage_parts = x11rb::NONE;
        }
        if self.root_damage != x11rb::NONE {
            let _ = conn.damage_destroy(self.root_damage);
            self.root_damage = x11rb::NONE;
        }

        for buffer in &mut self.buffers {
            if buffer.fence != x11rb::NONE {
                let _ = conn.sync_destroy_fence(buffer.fence);
                buffer.fence = x11rb::NONE;
            }
            if buffer.picture != x11rb::NONE {
                let _ = conn.render_free_picture(buffer.picture);
                buffer.picture = x11rb::NONE;
            }
            if buffer.pixmap != x11rb::NONE {
                let _ = conn.free_pixmap(buffer.pixmap);
                buffer.pixmap = x11rb::NONE;
            }
            buffer.in_use = false;
            buffer.serial = 0;
        }

        self.release_root_background(conn);
        self.children.clear();
        self.top_level.clear();
        self.root_pixmap_atoms.clear();

        self.copy_buffer = None;
        self.barrier_pending = None;
        self.barrier_since = None;
        self.pending_serial = None;
        self.pending_since = None;
        self.pending_size = None;
        self.hold_until = None;
        self.hole_retries = 0;
        self.copy_downgrades = 0;
        self.skip_strikes = 0;
        self.last_msc = 0;
        self.last_tick = None;
        self.msc_ready = false;
        self.dirty = true;
        self.sync_needed = true;
        for state in &mut self.damage {
            *state = DamageState::default();
        }

        if self.selection_owned {
            let still_owner = conn
                .get_selection_owner(self.cm_atom)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.owner == self.selection_window);
            if still_owner {
                let _ = conn.set_selection_owner(x11rb::NONE, self.cm_atom, x11rb::CURRENT_TIME);
            }
            self.selection_owned = false;
        }
        if self.selection_window != x11rb::NONE {
            let _ = conn.destroy_window(self.selection_window);
            self.selection_window = x11rb::NONE;
        }
        if self.overlay_acquired {
            let _ = conn.composite_release_overlay_window(self.root);
            self.overlay_acquired = false;
        }
        let _ = self.screen_num;
    }
}

fn active_crtc_boxes(conn: &RustConnection, root: Window) -> Option<Vec<(i16, i16, u16, u16)>> {
    let resources = conn
        .randr_get_screen_resources_current(root)
        .ok()?
        .reply()
        .ok()?;
    let mut boxes = Vec::new();
    for &crtc in &resources.crtcs {
        let Some(info) = conn
            .randr_get_crtc_info(crtc, resources.config_timestamp)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            continue;
        };
        if info.mode != 0 && info.width > 0 && info.height > 0 {
            boxes.push((info.x, info.y, info.width, info.height));
        }
    }
    Some(boxes)
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn make_entry(
    conn: &RustConnection,
    window: Window,
    visual_formats: &HashMap<Visualid, Pictformat>,
    format_depths: &HashMap<Pictformat, u8>,
    fallback_format: Pictformat,
) -> Option<WindowEntry> {
    let attrs = conn.get_window_attributes(window).ok()?.reply().ok()?;
    if attrs.class == WindowClass::INPUT_ONLY || attrs.map_state != MapState::VIEWABLE {
        return None;
    }
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let format = visual_formats
        .get(&attrs.visual)
        .copied()
        .filter(|format| format_depths.get(format) == Some(&geom.depth))
        .or_else(|| {
            Some(fallback_format)
                .filter(|format| *format != 0)
                .filter(|format| format_depths.get(format) == Some(&geom.depth))
        })?;
    Some(WindowEntry {
        pixmap: None,
        picture: None,
        format,
        depth: geom.depth,
        surface_w: 0,
        surface_h: 0,
        stale_since: None,
        repainted: false,
        x: geom.x,
        y: geom.y,
        w: geom.width,
        h: geom.height,
        bw: geom.border_width,
    })
}

fn create_surface(conn: &RustConnection, window: Window, entry: &mut WindowEntry) -> Result<()> {
    let pixmap = conn.generate_id()?;
    conn.composite_name_window_pixmap(window, pixmap)?.check()?;
    let picture = conn.generate_id()?;
    if let Err(err) = conn
        .render_create_picture(picture, pixmap, entry.format, &CreatePictureAux::new())?
        .check()
    {
        let _ = conn.free_pixmap(pixmap);
        return Err(err.into());
    }
    let (surface_w, surface_h) = conn
        .get_geometry(pixmap)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|geom| (geom.width, geom.height))
        .unwrap_or_else(|| {
            let border = u32::from(entry.bw) * 2;
            (
                (u32::from(entry.w) + border).min(u32::from(u16::MAX)) as u16,
                (u32::from(entry.h) + border).min(u32::from(u16::MAX)) as u16,
            )
        });
    entry.pixmap = Some(pixmap);
    entry.picture = Some(picture);
    entry.surface_w = surface_w;
    entry.surface_h = surface_h;
    entry.stale_since = None;
    entry.repainted = false;
    Ok(())
}

fn mark_resized(entry: &mut WindowEntry) {
    if entry.picture.is_some() && entry.stale_since.is_none() {
        entry.stale_since = Some(Instant::now());
        entry.repainted = false;
    }
}

fn release_surface(conn: &RustConnection, entry: &mut WindowEntry) {
    if let Some(picture) = entry.picture.take() {
        let _ = conn.render_free_picture(picture);
    }
    if let Some(pixmap) = entry.pixmap.take() {
        let _ = conn.free_pixmap(pixmap);
    }
    entry.surface_w = 0;
    entry.surface_h = 0;
    entry.stale_since = None;
    entry.repainted = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_union_clamp_and_intersection() {
        let a = Area::new(10, 10, 20, 20);
        let b = Area::new(25, 5, 30, 10);
        let u = a.union(b);
        assert_eq!((u.x1, u.y1, u.x2, u.y2), (10, 5, 55, 30));
        assert!(a.intersects(b));
        assert!(!a.intersects(Area::new(30, 10, 5, 5)));
        assert_eq!(
            Area::new(-10, -10, 30, 30).clamp(100, 100),
            Some(Area::new(0, 0, 20, 20))
        );
        assert_eq!(Area::new(200, 0, 10, 10).clamp(100, 100), None);
        assert_eq!(Area::new(-50, 0, 10, 10).clamp(100, 100), None);
    }

    #[test]
    fn area_rectangle_and_coverage() {
        let area = Area::new(4, 6, 100, 50);
        let rect = area.rectangle();
        assert_eq!((rect.x, rect.y, rect.width, rect.height), (4, 6, 100, 50));
        assert!(Area::new(0, 0, 1920, 1080).covers(1920, 1080));
        assert!(!area.covers(1920, 1080));
    }

    #[test]
    fn crtc_layout_detection() {
        let one = [(0, 0, 1920, 1080)];
        let mirrored = [(0, 0, 1920, 1080), (0, 0, 1920, 1080)];
        let extended = [(0, 0, 1920, 1080), (1920, 0, 1920, 1080)];
        assert_eq!(distinct_crtc_boxes(&one), 1);
        assert_eq!(distinct_crtc_boxes(&mirrored), 1);
        assert_eq!(distinct_crtc_boxes(&extended), 2);
        assert_eq!(distinct_crtc_boxes(&[]), 0);
    }

    #[test]
    fn present_copy_option_matches_the_protocol_bit() {
        assert_eq!(PRESENT_OPTION_COPY, 2);
    }

    fn entry_with_surface(has_surface: bool) -> WindowEntry {
        WindowEntry {
            pixmap: has_surface.then_some(1),
            picture: has_surface.then_some(2),
            format: 0,
            depth: 24,
            surface_w: if has_surface { 100 } else { 0 },
            surface_h: if has_surface { 80 } else { 0 },
            stale_since: None,
            repainted: false,
            x: 0,
            y: 0,
            w: 100,
            h: 80,
            bw: 0,
        }
    }

    #[test]
    fn resize_keeps_the_old_surface_until_the_client_repaints() {
        let mut entry = entry_with_surface(true);
        mark_resized(&mut entry);
        assert!(entry.stale_since.is_some());
        assert!(entry.picture.is_some());
        assert_eq!((entry.surface_w, entry.surface_h), (100, 80));
        let first = entry.stale_since;
        mark_resized(&mut entry);
        assert_eq!(entry.stale_since, first);
        let mut empty = entry_with_surface(false);
        mark_resized(&mut empty);
        assert!(empty.stale_since.is_none());
    }

    #[test]
    fn pending_damage_is_coalesced_per_object() {
        let mut pending = Vec::new();
        queue_damage(&mut pending, 7);
        queue_damage(&mut pending, 7);
        queue_damage(&mut pending, 9);
        queue_damage(&mut pending, 7);
        assert_eq!(pending, vec![7, 9]);
    }

    #[test]
    fn damage_is_tracked_per_back_buffer() {
        let mut first = DamageState::default();
        let mut second = DamageState::default();
        assert!(matches!(first.take(100, 100), FrameDamage::Full));
        assert!(matches!(second.take(100, 100), FrameDamage::Full));
        let changed = Area::new(10, 10, 20, 20);
        first.add(changed);
        second.add(changed);
        match first.take(100, 100) {
            FrameDamage::Region(area, rects) => {
                assert_eq!(area, changed);
                assert_eq!(rects.len(), 1);
            }
            _ => panic!("expected the changed region"),
        }
        assert!(matches!(second.take(100, 100), FrameDamage::Region(..)));
        assert!(matches!(first.take(100, 100), FrameDamage::Full));
    }

    #[test]
    fn damage_before_a_targets_first_full_paint_cannot_make_it_partial() {
        let mut state = DamageState::default();
        state.add(Area::new(10, 10, 5, 5));
        assert!(matches!(state.take(100, 100), FrameDamage::Full));
    }

    #[test]
    fn damage_that_is_entirely_off_screen_is_skipped() {
        let mut state = DamageState::default();
        state.everything(100, 100);
        assert!(matches!(state.take(100, 100), FrameDamage::Region(..)));
        state.add(Area::new(-500, -500, 10, 10));
        assert!(matches!(state.take(100, 100), FrameDamage::OffScreen));
    }

    #[test]
    fn resume_check_wakes_before_the_suspend_jump_can_be_missed() {
        assert!(RESUME_CHECK_INTERVAL < RESUME_JUMP);
    }

    #[test]
    fn a_single_downgrade_does_not_latch_the_copy_path() {
        const { assert!(COPY_DOWNGRADE_LIMIT > 1) };
        let mut downgrades = 0u8;
        downgrades = downgrades.saturating_add(1);
        assert!(downgrades < COPY_DOWNGRADE_LIMIT);
        downgrades = 0;
        assert_eq!(downgrades, 0);
    }

    #[test]
    fn suspend_time_is_the_boottime_minus_monotonic_gap() {
        let s = Duration::from_secs;
        assert_eq!(suspended_between((s(100), s(500)), (s(110), s(510))), s(0));
        assert_eq!(
            suspended_between((s(100), s(500)), (s(103), s(1103))),
            s(600)
        );
        assert_eq!(suspended_between((s(10), s(10)), (s(12), s(11))), s(0));
    }

    #[test]
    fn restart_backoff_grows_and_is_capped() {
        assert_eq!(restart_backoff(0), RESTART_BACKOFF[0]);
        assert_eq!(restart_backoff(1), RESTART_BACKOFF[0]);
        assert_eq!(restart_backoff(2), RESTART_BACKOFF[1]);
        assert_eq!(restart_backoff(200), *RESTART_BACKOFF.last().unwrap());
        // Recovery must stay automatic, so the cap is bounded.
        assert!(*RESTART_BACKOFF.last().unwrap() <= Duration::from_secs(30));
    }

    #[test]
    fn barrier_polling_budget_is_small_enough_for_every_frame() {
        // Each poll is a synchronous round trip paid on every frame.
        assert!(BARRIER_SPIN <= Duration::from_millis(1));
        assert!(BARRIER_POLL >= Duration::from_micros(200));
        let worst_case_polls = BARRIER_SPIN.as_micros() / BARRIER_POLL.as_micros() + 1;
        assert!(worst_case_polls <= 6, "{worst_case_polls} round trips per frame");
    }
}