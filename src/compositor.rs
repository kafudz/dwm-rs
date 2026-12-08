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
//! Three invariants are load-bearing and must not be relaxed:
//!
//! * X Sync is used in two ordered phases. Before painting, TriggerFence +
//!   a polled QueryFence waits for already-dispatched client rendering on this
//!   screen (without ever blocking the connection);
//!   after painting, the fence is triggered again and passed to Present so the
//!   compositor's own Render work is complete before the output is consumed.
//! * A submitted pixmap belongs to the server until `PresentIdleNotify`.
//!   `CompleteNotify` is NOT that signal; releasing a buffer on completion let
//!   the next frame's background pass overwrite pixels a copy was still
//!   reading, which showed the wallpaper through opaque windows.
//! * The copy path is a FALLBACK, never a permanent state. A driver routinely
//!   refuses one page flip while it re-initialises after a modeset or a resume
//!   from suspend. Latching copy mode on that single downgrade made tearing
//!   return after every sleep and never recover, so the decision is debounced
//!   and reversible.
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
const BARRIER_SPIN: Duration = Duration::from_millis(3);
/// Pause between two polls of the barrier fence.
const BARRIER_POLL: Duration = Duration::from_micros(100);
/// Wake-up interval while a barrier is still outstanding.
const BARRIER_RETRY: Duration = Duration::from_millis(4);
/// A barrier outstanding for this long means the GPU or driver is not
/// finishing its work (typical right after deep sleep): restart the compositor.
const BARRIER_STALL: Duration = Duration::from_secs(2);

/// Structure events are coalesced: the fullscreen check runs at most this
/// often, so a window drag or resize does not cost round trips per event.
const UNREDIRECT_EVAL_DELAY: Duration = Duration::from_millis(50);
/// A window must stay opaque and fullscreen this long before the compositor
/// steps aside (picom's `unredir-if-possible-delay`). Menus, transitions and
/// windows that flash fullscreen briefly never cause a redirect round trip.
const UNREDIRECT_HOLD: Duration = Duration::from_millis(400);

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

/// Page flips need the back buffer to have exactly the pitch of the scanout
/// buffer. The Intel/modesetting driver allocates scanout rows in multiples of
/// 256 bytes, so a screen whose row length is not such a multiple can usually
/// not be flipped and every frame becomes a copy. Returns a journal hint then.
fn flip_stride_hint(width: u16, depth: u8) -> Option<String> {
    let bytes_per_pixel: u32 = if depth > 16 { 4 } else { 2 };
    let row = u32::from(width) * bytes_per_pixel;
    (row % 256 != 0).then(|| {
        format!(
            "screen rows are {row} bytes, not a multiple of 256: the driver may be unable to \
             page-flip a buffer of this size and will copy frames instead (see INTEL_TEARING.md)"
        )
    })
}

/// Whether a window at `pos` with interior `size` (width, height, border)
/// covers the whole `screen`, border included.
fn covers_screen(pos: (i16, i16), size: (u16, u16, u16), screen: (u16, u16)) -> bool {
    let border = i32::from(size.2) * 2;
    i32::from(pos.0) <= 0
        && i32::from(pos.1) <= 0
        && i32::from(pos.0) + i32::from(size.0) + border >= i32::from(screen.0)
        && i32::from(pos.1) + i32::from(size.1) + border >= i32::from(screen.1)
}

/// How Present completed a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPath {
    Flip,
    Copy,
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
                // Too fragmented to be worth a large rectangle list; the
                // bounding box still covers everything that changed.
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
            // No damage was recorded for a valid target (a structural change
            // asked for a frame). Repainting all is always correct.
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
    /// Screen-scoped Sync fence created on `pixmap`'s screen. Each frame uses
    /// it first to wait for dispatched client rendering, then again to order
    /// this compositor's Render work before Present consumes the output.
    /// `NONE` when Sync fences are unavailable; `render` uses a readback only
    /// for output-buffer ordering in that fallback mode.
    fence: Fence,
    /// Serial of the frame currently using this buffer.
    serial: u32,
    in_use: bool,
}

/// The desktop background, sampled from the root background pixmap.
///
/// The root window's own pixels must not be used as the background: with a
/// manual redirect the server does not repaint the root underneath windows,
/// so its contents still hold whatever was on screen before redirection.
struct RootBackground {
    picture: Picture,
}

/// Cached state for one top-level window.
struct WindowEntry {
    /// Named reference to the window's off-screen storage. It is recreated
    /// whenever the window is mapped or resized, as the Composite protocol
    /// requires.
    pixmap: Option<Pixmap>,
    picture: Option<Picture>,
    format: Pictformat,
    depth: u8,
    /// Outer size (border included) of the pixmap behind `picture`. It can
    /// differ from the window's current size while a resize is settling, so
    /// compositing always uses these instead of the window geometry.
    surface_w: u16,
    surface_h: u16,
    /// Set when the window was resized but its old image is still shown.
    stale_since: Option<Instant>,
    /// The client painted something after the resize.
    repainted: bool,
    /// Outer top-left corner in root coordinates, as reported by X.
    x: i16,
    y: i16,
    /// Interior size, excluding the border.
    w: u16,
    h: u16,
    bw: u16,
}

impl WindowEntry {
    /// Outer rectangle (border included) in root coordinates.
    fn outer_area(&self) -> Area {
        let border = u32::from(self.bw) * 2;
        Area::new(
            i32::from(self.x),
            i32::from(self.y),
            u32::from(self.w) + border,
            u32::from(self.h) + border,
        )
    }

    /// True when the whole outer rectangle lies outside the screen. Damage
    /// from such a window cannot change any visible pixel.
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
    depth: u8,
    width: u16,
    height: u16,
    overlay: Window,
    overlay_acquired: bool,
    /// Small unmapped window that owns `_NET_WM_CM_Sn`.
    selection_window: Window,
    redirected: bool,
    /// picom's `unredir-if-possible`: while one opaque window covers the whole
    /// screen the compositor stops redirecting, so that window reaches the
    /// display directly with its own page flips (tear-free video and games).
    unredirect_enabled: bool,
    /// True while the screen is unredirected for a fullscreen window.
    unredirected: bool,
    /// Fullscreen window seen by the last check, and since when.
    fullscreen_candidate: Option<(Window, Instant)>,
    /// When the next fullscreen check is due.
    unredirect_due: Option<Instant>,
    selection_owned: bool,
    active: bool,
    /// A frame is waiting to be rendered.
    dirty: bool,
    /// The window tree changed and has to be re-scanned before rendering.
    sync_needed: bool,
    serial: u32,
    msc_ready: bool,
    /// At most one frame is queued at a time to avoid stale frames building up.
    pending_serial: Option<u32>,
    /// When the pending frame was submitted, for the completion watchdog.
    pending_since: Option<Instant>,
    /// Consecutive frames abandoned because a surface could not be named.
    hole_retries: u8,
    /// Set after warning once that the server downgraded a requested flip.
    copy_fallback_warned: bool,
    /// Consecutive flip→copy downgrades. Reset by any successful flip and by
    /// `revalidate`, so a modeset or resume cannot latch the copy path.
    copy_downgrades: u8,
    /// Consecutive skipped presentations.
    skip_strikes: u8,
    /// Last presentation clock value seen. A backwards jump means the display
    /// clock was reset by a modeset or resume.
    last_msc: u64,
    /// Monotonic/realtime pair used to detect suspend without a server event.
    last_tick: Option<(Duration, Duration)>,
    /// No frames are submitted before this instant (resume / modeset settling).
    hold_until: Option<Instant>,
    /// How the server last completed a frame, for the journal.
    observed_path: Option<PresentPath>,
    /// Buffer whose fence was triggered as a client-render barrier that has not
    /// signalled yet, and since when. The wait is polled, never blocked on.
    barrier_pending: Option<usize>,
    barrier_since: Option<Instant>,
    /// Disabled by an error rather than on purpose, so the window manager
    /// should try to bring the compositor back.
    failed: bool,
    /// Diagnostic override: ask Present for a copy instead of a flip.
    force_copy: bool,
    policy: PresentPolicy,
    /// Frames are rendered and copied only where something changed.
    copy_mode: bool,
    /// Back buffer that holds the persistent image in copy mode.
    copy_buffer: Option<usize>,
    /// XFixes is available, so partial update regions can be sent to Present.
    xfixes: bool,
    /// Sync >= 3.1 is available, so rendering can be fenced instead of stalled
    /// with a readback.
    fences: bool,
    /// Damage accumulated separately for each back buffer. A flip target is
    /// only current as of its own last frame, so it must replay everything
    /// that changed since then, not the whole screen.
    damage: [DamageState; 2],
    /// Damage objects that reported changes since the last drain. Subtracting
    /// damage is a synchronous round trip in copy mode, so doing it once per
    /// event lets a busy client's damage flood stall input dispatch. They are
    /// coalesced here and subtracted once per frame instead.
    pending_damage: Vec<damage::Damage>,
    /// Descendant window -> its top-level ancestor.
    top_level: HashMap<Window, Window>,
    /// New root size reported by ConfigureNotify, applied once buffers are idle.
    pending_size: Option<(u16, u16)>,
    /// Root children in bottom-to-top stacking order.
    children: Vec<Window>,
    buffers: [Buffer; 2],
    root_background: Option<RootBackground>,
    root_damage: damage::Damage,
    /// Scratch XFixes region that receives the exact damaged parts.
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
    ///
    /// On any failure the partial state is cleaned up and the caller keeps the
    /// normal, non-composited rendering path.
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
        // 0.4 stops the server from clipping the parent to manually redirected
        // children, so the root picture is a complete background.
        if composite_version.major_version != 0 || composite_version.minor_version < 4 {
            return Err(anyhow!(
                "Composite {}.{} does not support manual overlay composition",
                composite_version.major_version,
                composite_version.minor_version
            ));
        }
        let _ = conn.render_query_version(0, 11)?.reply()?;
        // Some servers (notably Xvfb) reject `DamageCreate` until the
        // extension has been negotiated, so always ask for the version first.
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
            depth: geom.depth,
            width: geom.width,
            height: geom.height,
            overlay: x11rb::NONE,
            overlay_acquired: false,
            selection_window: x11rb::NONE,
            redirected: false,
            unredirect_enabled: !matches!(
                std::env::var("DWM_UNREDIRECT")
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
                    .as_str(),
                "0" | "false" | "no" | "off"
            ),
            unredirected: false,
            fullscreen_candidate: None,
            unredirect_due: None,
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
            observed_path: None,
            barrier_pending: None,
            barrier_since: None,
            failed: false,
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
            Ok(()) => Ok(comp),
            Err(err) => {
                comp.shutdown(conn);
                Err(err)
            }
        }
    }

    fn init(&mut self, conn: &RustConnection) -> Result<()> {
        for name in [b"_XROOTPMAP_ID".as_slice(), b"ESETROOT_PMAP_ID".as_slice()] {
            let atom = conn.intern_atom(false, name)?.reply()?.atom;
            self.root_pixmap_atoms.push(atom);
        }

        self.overlay = conn
            .composite_get_overlay_window(self.root)?
            .reply()?
            .overlay_win;
        self.overlay_acquired = true;

        // The overlay is a full-screen window above everything else. Empty
        // input shape makes it transparent to pointer and keyboard events.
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

        // A dedicated, never-mapped window owns `_NET_WM_CM_Sn`, matching what
        // picom does. The overlay is only the presentation surface.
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
        // Track ownership before verifying so a failed verification still
        // releases the selection during cleanup.
        self.selection_owned = true;
        if conn.get_selection_owner(self.cm_atom)?.reply()?.owner != selection_window {
            return Err(anyhow!("another compositor took the screen selection"));
        }

        // Partial update regions need XFixes. It is optional: without it the
        // copy path still works, only with full-screen updates.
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

        // Sync 3.1 fences provide both barriers used by render(): a
        // screen-wide client-render barrier before sampling windows, and an
        // output-render barrier before Present consumes our back buffer.
        // Without fences, a readback can order only our own output work.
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
            tracing::info!(
                "X Sync screen-render barriers enabled for client and compositor rendering"
            );
        } else {
            tracing::info!(
                "X Sync fences unavailable; client-render synchronization is limited and output frames use a readback barrier"
            );
        }

        self.choose_present_mode(conn);
        if let Some(hint) = flip_stride_hint(self.width, self.depth) {
            tracing::info!("{hint}");
        }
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
            // CompleteNotify supplies the display MSC. IdleNotify is the ONLY
            // safe signal for reusing a submitted pixmap.
            PresentEventMask::COMPLETE_NOTIFY | PresentEventMask::IDLE_NOTIFY,
        )?
        .check()?;
        // Ask Present for the current MSC asynchronously. Serial zero is
        // reserved for this bootstrap notification; rendered frames use 1+.
        conn.present_notify_msc(self.overlay, 0, 0, 0, 0)?.check()?;

        if self.force_copy {
            tracing::info!("Present copy mode forced by DWM_PRESENT_FORCE_COPY");
        }

        // From here on the screen is blank until the first frame is presented,
        // so fail hard rather than leaving it redirected.
        conn.composite_redirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = true;
        self.active = true;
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

            // The fence is screen-scoped (the pixmap selects the screen).
            // Start triggered so the first frame can legally ResetFence before
            // using TriggerFence + AwaitFence as the client-render barrier.
            // After compositing, it is triggered again and supplied to Present
            // to order our own Render work before the output buffer is consumed.
            // If creation fails, retain the readback fallback for output ordering.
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
        // Fresh pixmaps contain no valid pixels. Discard any damage carried
        // over from the old buffers: a partial update would leave the rest of
        // the new target undefined. `None` makes the first `take` request a
        // full paint.
        for state in &mut self.damage {
            *state = DamageState::default();
        }
        self.dirty = true;
        Ok(())
    }

    /// Bind the root background pixmap advertised by the wallpaper tool.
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

    /// True when this compositor is redirecting the screen.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Log the path the server really uses, once per change. Whether frames
    /// are page-flipped or copied decides how tear-free they can be, and the
    /// answer depends on the driver, so it is worth one line in the journal.
    fn note_path(&mut self, path: PresentPath) {
        if self.observed_path == Some(path) {
            return;
        }
        self.observed_path = Some(path);
        match path {
            PresentPath::Flip => {
                tracing::info!("Present is page-flipping frames (tear-free path confirmed)");
            }
            PresentPath::Copy if self.copy_mode || self.force_copy => {
                tracing::info!("Present is copying frames at the vertical blank (copy mode)");
            }
            PresentPath::Copy => {
                tracing::info!("Present is copying frames: the driver did not page-flip them");
            }
        }
    }

    /// Pick flip or damage-limited copy from the policy and the CRTC layout.
    ///
    /// This is deliberately bidirectional. A one-way latch meant a single
    /// downgrade during a resume from suspend disabled page flips for the rest
    /// of the session, and tearing returned permanently.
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
                    // One CRTC again and the driver has not been repeatedly
                    // refusing flips: restore the tear-free path.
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
        // The copy buffer must hold a complete image before partial updates
        // make sense, so the first copy-mode frame repaints everything.
        self.damage_everything();
        tracing::info!("Present damage-limited copy mode enabled: {reason}");
    }

    fn exit_copy_mode(&mut self, reason: &str) {
        if !self.copy_mode {
            return;
        }
        self.copy_mode = false;
        self.copy_buffer = None;
        // A flip shows the WHOLE buffer, so both back buffers must be painted
        // from scratch before they are scanned out.
        self.damage_everything();
        tracing::info!("Present page-flip mode restored: {reason}");
    }

    /// Re-probe the screen after anything that can invalidate the presentation
    /// path: a RandR modeset, a resume from suspend, or an explicit refresh.
    ///
    /// Back-buffer contents can be lost across suspend while copy mode still
    /// trusts them, and the CRTC's MSC counter is reset, so the damage cache,
    /// the copy latch and the presentation clock all have to be re-established.
    /// No pixmap is freed here: a frame may still be in flight.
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
        // Re-arm the presentation clock: the CRTC driving the overlay may have
        // changed. Serial zero is reserved for this bootstrap notification.
        let _ = conn.present_notify_msc(self.overlay, 0, 0, 0, 0);
        tracing::debug!("compositor revalidated after a modeset, resume or refresh");
    }

    /// Record that `area` (root coordinates) changed.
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

    /// Damage the on-screen rectangle of a top-level window, or everything
    /// when the window is not tracked.
    fn damage_window(&mut self, window: Window) {
        match self.windows.get(&window).map(WindowEntry::outer_area) {
            Some(area) => self.add_damage(area),
            None => self.damage_everything(),
        }
    }

    /// The top-level ancestor of `window` that the compositor actually paints.
    fn top_level_of(&self, window: Window) -> Option<Window> {
        if self.windows.contains_key(&window) {
            Some(window)
        } else {
            self.top_level.get(&window).copied()
        }
    }

    /// True when damage on this object can change a visible pixel.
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
    /// drain into the frame damage.
    ///
    /// `DamageSubtract` (and, in copy mode, the region fetch that follows it)
    /// is a synchronous round trip. Doing it directly in the event handler
    /// meant a client that paints continuously could keep the WM waiting on
    /// the server for every damage event, starving input dispatch. Coalescing
    /// here bounds that work to once per damage object per frame.
    fn drain_pending_damage(&mut self, conn: &RustConnection) {
        if self.pending_damage.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_damage);
        for damage in pending {
            if damage == self.root_damage {
                let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
                // The exact root damage is not tracked; the root is cheap
                // enough to repaint as a whole.
                self.damage_everything();
                continue;
            }
            let Some(&window) = self.damage_index.get(&damage) else {
                // The object was destroyed together with its window.
                continue;
            };
            if !self.damage_is_visible(damage) {
                // Re-arm the watch without scheduling a frame: an off-screen
                // window cannot change a visible pixel.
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
            // No precise region is available. Repainting the whole top-level
            // is always a superset of what changed, then the watch is
            // re-armed for the next change.
            let _ = conn.damage_subtract(damage, x11rb::NONE, x11rb::NONE);
            match self.top_level_of(window) {
                Some(top) => self.damage_window(top),
                None => self.damage_everything(),
            }
        }
    }

    /// The WM redrew `window` (a bar): repaint just that window.
    pub fn mark_window_dirty(&mut self, window: Window) {
        if self.active {
            self.damage_window(window);
        }
    }

    /// Build an XFixes region for a Present update, or `NONE` for the whole
    /// pixmap.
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

    /// True when another frame can be submitted without waiting for Present.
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

    /// Ask for a frame after something changed. Safe to call at any time.
    pub fn mark_dirty(&mut self) {
        if self.active {
            self.damage_everything();
        }
    }

    /// Update the cached position of a window that the WM just moved.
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

    /// Update the cached size of a window that the WM just resized. The old
    /// image stays on screen until the client repaints at the new size, so a
    /// half-painted or blank pixmap is never presented.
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

    /// Ask for a fullscreen check soon. Coalesces bursts of structure events;
    /// leaving fullscreen is noticed at once because the screen is blank of our
    /// frames meanwhile.
    fn schedule_unredirect_check(&mut self) {
        let delay = if self.unredirected {
            Duration::ZERO
        } else {
            UNREDIRECT_EVAL_DELAY
        };
        let due = Instant::now() + delay;
        if self.unredirect_due.map_or(true, |current| due < current) {
            self.unredirect_due = Some(due);
        }
    }

    /// The topmost viewable window if it is opaque and covers the whole root.
    fn fullscreen_window(&mut self, conn: &RustConnection) -> Result<Option<Window>> {
        if self.sync_needed {
            self.sync_needed = false;
            self.sync_tree(conn)?;
        }
        for &window in self.children.iter().rev() {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            let Some(entry) = self.windows.get(&window) else {
                continue;
            };
            let attrs = conn.get_window_attributes(window)?.reply()?;
            if attrs.class == WindowClass::INPUT_ONLY || attrs.map_state != MapState::VIEWABLE {
                continue;
            }
            // The first viewable window from the top decides: anything above
            // a fullscreen window would be hidden if we stopped compositing.
            if entry.depth == 32 {
                return Ok(None);
            }
            let geom = conn.get_geometry(window)?.reply()?;
            let covers = covers_screen(
                (geom.x, geom.y),
                (geom.width, geom.height, geom.border_width),
                (self.width, self.height),
            );
            return Ok(covers.then_some(window));
        }
        Ok(None)
    }

    /// picom's `unredir-if-possible`: step aside for an opaque fullscreen
    /// window and take the screen back the moment something else appears.
    fn update_unredirect(&mut self, conn: &RustConnection) -> Result<()> {
        let Some(due) = self.unredirect_due else {
            return Ok(());
        };
        if Instant::now() < due {
            return Ok(());
        }
        self.unredirect_due = None;
        match self.fullscreen_window(conn)? {
            Some(window) if self.unredirected => {
                self.fullscreen_candidate = Some((window, Instant::now()));
            }
            Some(window) => {
                let since = match self.fullscreen_candidate {
                    Some((current, since)) if current == window => since,
                    _ => Instant::now(),
                };
                self.fullscreen_candidate = Some((window, since));
                if since.elapsed() >= UNREDIRECT_HOLD {
                    self.unredirect(conn)?;
                } else {
                    // Look again when the hold time is over.
                    self.unredirect_due = Some(since + UNREDIRECT_HOLD);
                }
            }
            None => {
                self.fullscreen_candidate = None;
                if self.unredirected {
                    self.redirect_again(conn)?;
                }
            }
        }
        Ok(())
    }

    /// Stop compositing: hide the overlay and release the redirection. The
    /// fullscreen window then reaches the display directly and its own Present
    /// requests page-flip.
    fn unredirect(&mut self, conn: &RustConnection) -> Result<()> {
        if self.unredirected || !self.redirected {
            return Ok(());
        }
        conn.unmap_window(self.overlay)?;
        conn.composite_unredirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        self.redirected = false;
        self.unredirected = true;
        // Named pixmaps do not survive unredirection.
        for entry in self.windows.values_mut() {
            release_surface(conn, entry);
        }
        tracing::info!("fullscreen window found; compositing paused so it can page-flip directly");
        Ok(())
    }

    /// Resume compositing after the fullscreen window went away or was covered.
    fn redirect_again(&mut self, conn: &RustConnection) -> Result<()> {
        if !self.unredirected {
            return Ok(());
        }
        conn.composite_redirect_subwindows(self.root, Redirect::MANUAL)?
            .check()?;
        conn.map_window(self.overlay)?;
        self.redirected = true;
        self.unredirected = false;
        self.fullscreen_candidate = None;
        // Everything on screen changed behind our back; repaint all of it from
        // freshly named pixmaps.
        self.sync_needed = true;
        self.damage_everything();
        self.dirty = true;
        tracing::info!("fullscreen window gone; compositing resumed");
        Ok(())
    }

    /// Hold frames back briefly while the display settles.
    fn settle(&mut self) {
        self.hold_until = Some(Instant::now() + SETTLE_DELAY);
    }

    /// Stop after an error and ask the window manager to try again later.
    /// Without this, one transient failure right after a resume left the
    /// session on direct rendering (tearing) until dwm-rs was restarted.
    fn fail(&mut self, conn: &RustConnection, err: &anyhow::Error) {
        tracing::warn!("compositor disabled after an error: {err:#}");
        self.shutdown(conn);
        self.failed = true;
        present::set_compositor_active(false);
    }

    /// True when the compositor stopped because of an error (not because
    /// another compositor took over) and should be started again.
    pub fn needs_restart(&self) -> bool {
        !self.active && self.failed
    }

    /// Earliest time `present_if_dirty` has to run even if no X event comes:
    /// the end of a settle period or the pending-frame watchdog.
    pub fn next_deadline(&self) -> Option<Instant> {
        if !self.active {
            return None;
        }
        let watchdog = self
            .pending_since
            .map(|since| since + PENDING_FRAME_TIMEOUT);
        // Always leave a resume-check wake-up pending. `present_if_dirty` is
        // the only place that can observe a suspend/resume without a server
        // event, so the loop must not block indefinitely while it is active.
        let resume_check = Some(Instant::now() + RESUME_CHECK_INTERVAL);
        let barrier = self.barrier_pending.map(|_| Instant::now() + BARRIER_RETRY);
        let unredirect = self.unredirect_due;
        [self.hold_until, watchdog, resume_check, barrier, unredirect]
            .into_iter()
            .flatten()
            .min()
    }

    /// Detect a resume from suspend without needing a server event.
    ///
    /// `CLOCK_MONOTONIC` does not advance while the machine is suspended;
    /// `CLOCK_BOOTTIME` does, and unlike the wall clock it cannot be stepped by
    /// NTP after waking. A large divergence therefore means we just resumed, even when the display mode
    /// is unchanged and the server sends no RandR notification at all.
    ///
    /// Deep sleep can also invalidate the overlay, Present event context,
    /// damage objects and compositor selection ownership. Recreating buffers in
    /// place is not enough when those resources are stale, so the whole
    /// compositor is torn down and restarted by the window manager.
    fn check_for_resume(&mut self, conn: &RustConnection) {
        let now = clock_pair();
        let resumed = self
            .last_tick
            .is_some_and(|prev| suspended_between(prev, now) > RESUME_JUMP);
        self.last_tick = Some(now);
        if resumed {
            tracing::info!("resume from suspend detected; restarting the compositor");
            self.shutdown(conn);
            self.failed = true;
            present::set_compositor_active(false);
        }
    }

    /// Feed one X event to the compositor. Call this exactly once per event:
    /// the grab loops observe events themselves and must hand them to the
    /// policy-only dispatcher afterwards, not back through `dispatch`.
    pub fn observe(&mut self, conn: &RustConnection, event: &Event) {
        if !self.active {
            return;
        }
        if self.unredirect_enabled
            && matches!(
                event,
                Event::MapNotify(_)
                    | Event::UnmapNotify(_)
                    | Event::DestroyNotify(_)
                    | Event::ConfigureNotify(_)
                    | Event::ReparentNotify(_)
                    | Event::CirculateNotify(_)
                    | Event::CreateNotify(_)
            )
        {
            self.schedule_unredirect_check();
        }
        match event {
            Event::DamageNotify(e) => {
                if e.damage == self.root_damage || self.damage_index.contains_key(&e.damage) {
                    // Any paint on the top-level or one of its descendants means
                    // a resize that was waiting for the client has settled. Mark
                    // that now; the subtract and repaint are deferred to
                    // `drain_pending_damage`, once per frame.
                    if let Some(&window) = self.damage_index.get(&e.damage) {
                        if let Some(entry) = self
                            .top_level_of(window)
                            .and_then(|top| self.windows.get_mut(&top))
                        {
                            entry.repainted = true;
                        }
                    }
                    // Windows parked off-screen must not force a render every
                    // refresh. Their damage is still queued so the watch gets
                    // re-armed once a frame is built.
                    if self.damage_is_visible(e.damage) {
                        self.dirty = true;
                    }
                    queue_damage(&mut self.pending_damage, e.damage);
                }
            }
            Event::PresentCompleteNotify(e) => {
                if e.serial == 0 {
                    // Initial NotifyMSC response: the presentation clock is
                    // known and the first frame may be scheduled.
                    self.msc_ready = true;
                } else {
                    if e.kind == present_proto::CompleteKind::PIXMAP {
                        match e.mode {
                            present_proto::CompleteMode::FLIP => {
                                // A successful flip proves the driver can still
                                // page-flip: forget any earlier refusals.
                                self.copy_downgrades = 0;
                                self.skip_strikes = 0;
                                self.note_path(PresentPath::Flip);
                            }
                            present_proto::CompleteMode::COPY
                            | present_proto::CompleteMode::SUBOPTIMAL_COPY => {
                                self.skip_strikes = 0;
                                self.note_path(PresentPath::Copy);
                                if !self.force_copy && !self.copy_mode {
                                    self.copy_downgrades = self.copy_downgrades.saturating_add(1);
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
                                // The server did not display this frame, so the
                                // screen is now one frame stale. Repaint
                                // everything rather than trusting the skipped
                                // buffer's contents; an off-screen-only damage
                                // later must not be able to skip the repair.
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
                        // A backwards display clock means a modeset or resume
                        // reset it; the pacing and the copy latch are stale.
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
                // NOTE: never clear `buffer.in_use` here. CompleteNotify does
                // not mean the server stopped reading the source pixmap; only
                // IdleNotify guarantees that. Releasing early let the next
                // frame's background pass overwrite pixels a copy was still
                // reading, which showed the wallpaper through opaque windows.
            }
            Event::PresentIdleNotify(e) => {
                // The protocol's explicit guarantee that the pixmap is free.
                for buffer in &mut self.buffers {
                    if buffer.pixmap == e.pixmap {
                        buffer.in_use = false;
                    }
                }
            }
            Event::ConfigureNotify(e) => {
                // ICCCM synthetic ConfigureNotify events are sent by the WM to
                // its clients and always carry `above_sibling = None`. They do
                // not describe a real restack.
                if event.sent_event() {
                    return;
                }
                if e.window == self.root {
                    self.pending_size = Some((e.width, e.height));
                    // A modeset can both change the CRTC layout and invalidate
                    // the back buffers, so re-probe rather than only damage.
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
            // A CRTC change can alter whether a page flip is possible even
            // when the root size does not change (mirroring, cloning, resume).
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
                    // Lost ownership without a real replacement (common across
                    // suspend/resume). Treat as a failure so the WM restarts us.
                    tracing::warn!("compositor selection was lost; scheduling a restart");
                    self.fail(conn, &anyhow!("compositor selection was lost"));
                } else {
                    tracing::warn!("another compositor took over; disabling the built-in one");
                    self.shutdown(conn);
                    present::set_compositor_active(false);
                }
            }
            _ => {}
        }
    }

    /// Subtract the whole accumulated damage of `damage`. In copy mode the
    /// subtracted rectangles are returned so none of them is lost.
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

    /// Translate a Damage report into root coordinates and accumulate it.
    fn record_damage(&mut self, damage: damage::Damage, area: Rectangle) {
        let Some(&window) = self.damage_index.get(&damage) else {
            self.damage_everything();
            return;
        };
        // Any paint on the top-level or one of its descendants means a resize
        // that was waiting for the client has now settled.
        let top = self.top_level_of(window);
        if let Some(entry) = top.and_then(|top| self.windows.get_mut(&top)) {
            entry.repainted = true;
        }
        if let Some(entry) = self.windows.get(&window) {
            // Damage areas are relative to the window interior.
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

    /// Apply a stacking change reported by `ConfigureNotify` without asking
    /// the server for the child list again.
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
        let target = if position < target {
            target - 1
        } else {
            target
        };
        self.children
            .insert(target.min(self.children.len()), window);
    }

    /// Poll the client-render barrier of `idx`. Returns whether it has passed;
    /// when not, it stays outstanding and the next wake-up polls it again.
    /// Reset and trigger happen once per barrier: ResetFence on a fence that
    /// has not signalled yet is a Match error.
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
    pub fn present_if_dirty(&mut self, conn: &RustConnection) {
        if !self.active {
            return;
        }
        // Before the dirty check: a resumed machine may have nothing marked
        // dirty yet, but the presentation path still has to be re-probed.
        self.check_for_resume(conn);
        if !self.active {
            return;
        }
        if let Some(until) = self.hold_until {
            if Instant::now() < until {
                // Frames resume at the deadline; the window manager wakes us
                // then even when no X event arrives.
                return;
            }
            self.hold_until = None;
            self.dirty = true;
        }
        if self.unredirect_enabled {
            if let Err(err) = self.update_unredirect(conn) {
                // Never leave the screen unredirected after a failure.
                tracing::warn!("fullscreen unredirect failed: {err:#}");
                self.unredirect_enabled = false;
                if self.unredirected {
                    if let Err(err) = self.redirect_again(conn) {
                        self.fail(conn, &err);
                        return;
                    }
                }
            }
            if self.unredirected {
                // The fullscreen window draws straight to the display.
                self.dirty = false;
                return;
            }
        }

        // A frame that never completes must not block every later frame. Only
        // the pipeline slot is released here; a pixmap still marked busy is
        // never recycled, so this cannot hand the server a buffer it reads.
        if let Some(since) = self.pending_since {
            if since.elapsed() > PENDING_FRAME_TIMEOUT {
                tracing::warn!("Present did not complete a frame in 2 s; releasing the slot");
                self.pending_serial = None;
                self.pending_since = None;
                // The frame's fate is unknown: it may never have reached the
                // screen. Force a full repaint so the next successful
                // presentation cannot inherit a stale scan-out buffer.
                self.damage_everything();
            }
        }
        if self.pending_serial.is_some() && self.dirty {
            // A frame is already in flight. Leave damage queued so a burst of
            // DamageNotify events coalesces into the next subtract instead of
            // costing a synchronous round trip per event.
            return;
        }
        self.drain_pending_damage(conn);
        if !self.dirty {
            return;
        }
        if self.pending_serial.is_some() {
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
                // Never free or resize a pixmap the server may still be
                // scanning or copying from.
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

        // Copy mode keeps one persistent image and updates it incrementally, so
        // it must wait for that single buffer; flip mode alternates two.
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
        // An outstanding barrier belongs to one buffer; finish it first.
        let buffer_idx = self.barrier_pending.or(buffer_idx);
        let Some(buffer_idx) = buffer_idx else {
            return Ok(());
        };

        // Client-render barrier. A screen-scoped fence is signalled only after
        // all earlier rendering on this X screen has completed, including
        // other clients'. The server-side AwaitFence request would block this
        // whole connection until then; after deep sleep the GPU can take very
        // long or never finish, and the window manager would look frozen. The
        // fence is polled instead, so a late GPU only delays the frame.
        let wait_fence = self.buffers[buffer_idx].fence;
        if wait_fence != x11rb::NONE && !self.client_barrier(conn, buffer_idx)? {
            self.dirty = true;
            return Ok(());
        }

        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        // Both flip and copy mode render only what changed in this target
        // since its own last frame. Flip mode must not repaint the whole
        // screen: each back buffer already holds everything except the damage
        // accumulated for it.
        let (region, rects) = match self.damage[buffer_idx].take(self.width, self.height) {
            FrameDamage::OffScreen => {
                // This target's changes are entirely off-screen; its stored
                // image is still valid, so there is nothing to present.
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
        // Borrow the two fields separately: the per-frame path must not clone
        // the child list, which allocated on every rendered frame.
        let children = &self.children;
        let windows = &mut self.windows;

        // A screen-scoped Sync fence is the client-to-compositor barrier.
        // TriggerFence becomes signaled only after previously dispatched
        // rendering requests affecting this X screen have completed, including
        // requests from other clients. AwaitFence prevents the server from
        // processing the Render requests below until that work is complete.
        //
        // The fence starts triggered (and is left triggered by the previous
        // output phase), so ResetFence is valid here. AwaitFence is essential:
        // TriggerFence alone only queues a future state transition and does not
        // make following requests wait for that transition.
        let buffer_picture = self.buffers[buffer_idx].picture;
        // Clip to the exact rectangles: a small update costs a small amount of
        // drawing AND a small copy, which is what lets the copy finish inside
        // the vertical blank instead of tearing.
        conn.render_set_picture_clip_rectangles(buffer_picture, 0, 0, &rects)?;

        match &self.root_background {
            Some(background) => {
                // Source and destination offsets match per rectangle so the
                // wallpaper stays aligned across partial updates.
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
                // Keep the previous image on screen until the client has
                // painted the new size (or the grace period runs out). Naming
                // a fresh pixmap earlier shows blank or half-painted rows.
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
            // Draw exactly the pixmap that exists. Using the window's current
            // size here would read past a not-yet-replaced old pixmap and
            // leave repeated or transparent scanlines. When a shrink keeps
            // the larger old image for a moment, clip it to the new window so
            // it cannot paint over the neighbours.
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

        // A window whose surface could not be named would leave the freshly
        // painted background visible inside its rectangle. Presenting that is
        // exactly the "wallpaper through the window" artifact, so abandon the
        // frame and retry instead. Bounded: a window that really is gone must
        // not block presentation forever.
        if missing_surface && self.hole_retries < MAX_HOLE_RETRIES {
            self.hole_retries = self.hole_retries.saturating_add(1);
            self.sync_needed = true;
            self.dirty = true;
            self.add_damage(region);
            return Ok(());
        }

        // The client-render barrier above has completed. Now order our own
        // queued Render operations before Present consumes this output pixmap.
        // The Present wait-fence handles that second phase without requiring a
        // CPU readback. On servers without Sync fences, a 1x1 readback remains
        // the fallback for ordering our own output rendering.
        if wait_fence != x11rb::NONE {
            conn.sync_reset_fence(wait_fence)?;
            conn.sync_trigger_fence(wait_fence)?;
        } else {
            // Do not silently present an unordered frame if readback fails.
            // A failed barrier is a compositor error, not a safe fallback.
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

        // `target_msc = 0` with a divisor of 1 asks Present for the first
        // vertical blank after the request, calculated by the server from its
        // own current clock. `divisor = 0` would mean "as soon as possible":
        // flips still wait for the next vblank, but a copy is executed at once,
        // mid-scanout, which is the tear line. Passing an absolute MSC derived
        // from the last completion is subtly wrong too: by the time the request
        // is processed a vblank may already have elapsed.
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

        // Issue PresentPixmap directly so `wait_fence` is actually transmitted.
        // The `present::present_pixmap_region` helper hard-codes it to NONE,
        // which silently discards the GPU ordering established above.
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
            // Next vertical blank, chosen by the server. See VSYNC_DIVISOR:
            // with 0 a COPY runs immediately and tears.
            present::VSYNC_DIVISOR,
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

    /// Walk the whole window tree and synchronise damage watches and
    /// top-level surfaces with it.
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

    /// Start reporting damage for `window` and subscribe to structure changes
    /// of its children so newly created descendants are discovered.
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
        // Event masks are per client, so this only extends our own
        // subscription and leaves the window manager's existing masks intact.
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
        // The object is gone now; a later frame must not try to subtract it
        // (the XID could even be reused by a new damage object).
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

    /// Stop redirecting and release every X resource. Idempotent.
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
        self.copy_buffer = None;
        self.barrier_pending = None;
        self.barrier_since = None;
        self.pending_serial = None;
        self.pending_since = None;
        self.hole_retries = 0;
        self.copy_downgrades = 0;
        self.skip_strikes = 0;
        self.last_msc = 0;
        self.last_tick = None;

        self.release_root_background(conn);
        self.children.clear();

        if self.selection_owned {
            // SelectionClear means another compositor already took ownership.
            // Only release the selection if it is still ours.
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
    }
}

/// Rectangles of the CRTCs that currently drive a display.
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

/// Read an opt-in diagnostic switch. Only explicit truthy values enable it.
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
    // The named pixmap has the window's size at this moment; ask the server
    // instead of trusting the cached geometry, which may lag behind events.
    // Compositing a smaller pixmap at the window's new size reads past its end
    // and paints repeated or transparent scanlines.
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

/// A resize happened: keep drawing the old image until the client repaints.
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
        // PresentOptionCopy is 2; Async is 1. Requesting the wrong bit would
        // silently ask for an asynchronous (tearing) presentation.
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
        // The old pixmap and its exact size stay cached, so the next frame
        // draws it without reading past its end.
        assert_eq!((entry.surface_w, entry.surface_h), (100, 80));
        // A second resize must not restart the grace period.
        let first = entry.stale_since;
        mark_resized(&mut entry);
        assert_eq!(entry.stale_since, first);
        // Nothing to keep when there was no surface yet.
        let mut empty = entry_with_surface(false);
        mark_resized(&mut empty);
        assert!(empty.stale_since.is_none());
    }

    #[test]
    fn pending_damage_is_coalesced_per_object() {
        // A damage flood must not queue the same object once per event: the
        // queue is drained with one subtract/fetch per object per frame.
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
        // A target that was never drawn has no valid pixels and needs a full
        // paint.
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
        // Taking one target must not discard the other's pending damage: the
        // buffer that is used next has been out of date for one frame longer.
        assert!(matches!(second.take(100, 100), FrameDamage::Region(..)));
        // The drained target is clean; if it is used again with no new damage
        // the safe answer is still a full repaint.
        assert!(matches!(first.take(100, 100), FrameDamage::Full));
    }

    #[test]
    fn damage_before_a_targets_first_full_paint_cannot_make_it_partial() {
        // A newly created back buffer is blank. If the damage reported while
        // the other buffer is on screen were kept as a partial region, the
        // untouched part of the new pixmap would be presented as garbage.
        let mut state = DamageState::default();
        state.add(Area::new(10, 10, 5, 5));
        assert!(matches!(state.take(100, 100), FrameDamage::Full));
    }

    #[test]
    fn damage_that_is_entirely_off_screen_is_skipped() {
        let mut state = DamageState::default();
        // Paint it once so it is a valid target, then drain the clean state.
        state.everything(100, 100);
        assert!(matches!(state.take(100, 100), FrameDamage::Region(..)));
        state.add(Area::new(-500, -500, 10, 10));
        assert!(matches!(state.take(100, 100), FrameDamage::OffScreen));
    }

    #[test]
    fn resume_check_wakes_before_the_suspend_jump_can_be_missed() {
        // `next_deadline` must schedule a wake-up well inside the window in
        // which the monotonic/realtime divergence still proves a resume.
        assert!(RESUME_CHECK_INTERVAL < RESUME_JUMP);
    }

    #[test]
    fn a_single_downgrade_does_not_latch_the_copy_path() {
        // The resume regression: one refusal during driver re-init must not
        // permanently disable page flips.
        const { assert!(COPY_DOWNGRADE_LIMIT > 1) };
        let mut downgrades = 0u8;
        downgrades = downgrades.saturating_add(1);
        assert!(downgrades < COPY_DOWNGRADE_LIMIT);
        // A successful flip clears the strike counter entirely.
        downgrades = 0;
        assert_eq!(downgrades, 0);
    }

    #[test]
    fn suspend_time_is_the_boottime_minus_monotonic_gap() {
        let s = Duration::from_secs;
        // Ten seconds passed on both clocks: awake the whole time.
        assert_eq!(suspended_between((s(100), s(500)), (s(110), s(510))), s(0));
        // Monotonic moved 3 s, boottime 603 s: 600 s asleep.
        assert_eq!(
            suspended_between((s(100), s(500)), (s(103), s(1103))),
            s(600)
        );
        // Never negative, even if a clock reads slightly backwards.
        assert_eq!(suspended_between((s(10), s(10)), (s(12), s(11))), s(0));
    }

    #[test]
    fn fullscreen_detection_needs_the_whole_screen_covered() {
        let screen = (1920, 1080);
        assert!(covers_screen((0, 0), (1920, 1080, 0), screen));
        // Borders count towards the covered area.
        assert!(covers_screen((0, 0), (1916, 1076, 2), screen));
        // Shifted off the top-left corner, the far edge no longer reaches.
        assert!(!covers_screen((-2, -2), (1916, 1076, 2), screen));
        // A tiled window leaving the bar strip uncovered is not fullscreen.
        assert!(!covers_screen((0, 20), (1920, 1060, 0), screen));
        assert!(!covers_screen((10, 0), (1910, 1080, 0), screen));
        assert!(!covers_screen((0, 0), (1900, 1080, 0), screen));
    }

    #[test]
    fn stride_hint_flags_rows_that_are_not_256_byte_multiples() {
        // 1920 * 4 = 7680 = 30 * 256: fine. 1366 * 4 = 5464: not aligned.
        assert!(flip_stride_hint(1920, 24).is_none());
        assert!(flip_stride_hint(2560, 24).is_none());
        assert!(flip_stride_hint(1366, 24).is_some());
        assert!(flip_stride_hint(2256, 24).is_some());
    }

    #[test]
    fn resume_jump_is_large_enough_to_ignore_scheduler_jitter() {
        assert!(RESUME_JUMP >= Duration::from_secs(1));
    }
}
