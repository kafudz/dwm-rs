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
//! 4. Paint the root background and every visible window into one of two
//!    full-screen back buffers with `Render`.
//! 5. Trigger the same buffer's fence after composition and pass it to Present,
//!    so the server cannot read the output before our Render work has completed.
//!
//! Two invariants are load-bearing and must not be relaxed:
//!
//! * X Sync is used in two ordered phases. Before painting, TriggerFence +
//!   AwaitFence waits for already-dispatched client rendering on this screen;
//!   after painting, the fence is triggered again and passed to Present so the
//!   compositor's own Render work is complete before the output is consumed.
//! * A submitted pixmap belongs to the server until `PresentIdleNotify`.
//!   `CompleteNotify` is NOT that signal; releasing a buffer on completion let
//!   the next frame's background pass overwrite pixels a copy was still
//!   reading, which showed the wallpaper through opaque windows.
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
use x11rb::protocol::xproto::EXPOSE_EVENT;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ConnectionExt as XprotoConnectionExt,
    CreateWindowAux, EventMask, ExposeEvent, Gravity, ImageFormat, MapState, Pixmap, Rectangle,
    Visualid, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::present;

/// X Present protocol bit for `PresentOptionCopy`.
const PRESENT_OPTION_COPY: u32 = 1 << 1;

/// Copy-mode frames between page-flip recovery probes. A transient
/// downgrade (typically right after resume, while the driver reinitialises)
/// must not latch damage-copy mode forever: large damage copies can miss
/// the vertical blank and tear, while a successful flip is tear-free.
const COPY_FLIP_PROBE_INTERVAL: u32 = 180;

/// Whether this frame should probe for page-flip recovery in copy mode.
fn flip_probe_due(copy_mode: bool, auto_policy: bool, force_copy: bool, copy_frames: u32) -> bool {
    copy_mode
        && auto_policy
        && !force_copy
        && copy_frames > 0
        && copy_frames % COPY_FLIP_PROBE_INTERVAL == 0
}

/// Precise damage rectangles are kept up to this count. Beyond it the frame
/// falls back to the bounding box, which is still correct but copies more
/// pixels than strictly necessary.
const MAX_DAMAGE_RECTS: usize = 32;

/// A submitted frame that never completes must not wedge the pipeline. Two
/// seconds is far beyond any plausible vertical blank interval.
const PENDING_FRAME_TIMEOUT: Duration = Duration::from_secs(2);

/// Gaps between the repaints that follow a resize. A client repaints its new
/// backing pixmap some time after the ConfigureNotify, and a damage report can
/// describe only part of what it drew; the repaints make sure a stale edge
/// line (a border strip, or the unpainted padding of a terminal grid) never
/// stays on screen once the client has settled.
const RESIZE_SETTLE_STEPS: [Duration; 3] = [
    Duration::from_millis(24),
    Duration::from_millis(60),
    Duration::from_millis(150),
];

/// Consecutive frames abandoned because a window surface was missing. Bounded
/// so a genuinely dead window cannot stall presentation forever.
const MAX_HOLE_RETRIES: u8 = 3;

/// Present frames that may time out in a row before the compositor declares
/// its output path dead and asks the WM to rebuild it.
const MAX_STALLED_FRAMES: u8 = 3;
/// Frames in a row that gave up on an unnameable window surface before the
/// compositor assumes its Composite state is stale and asks for a rebuild.
const MAX_HOLE_FRAMES: u8 = 4;
/// Output buffers rebuilt inside one `BUFFER_REBUILD_WINDOW` that count as a
/// runaway allocation loop.
const MAX_BUFFER_REBUILDS: u8 = 6;
const BUFFER_REBUILD_WINDOW: Duration = Duration::from_secs(10);

/// Runtime health of the compositor's output path. Pure bookkeeping so the
/// recovery thresholds can be tested without an X server.
#[derive(Debug, Default)]
struct Health {
    stalled_frames: u8,
    hole_frames: u8,
    rebuilds: Vec<Instant>,
}

impl Health {
    /// A Present frame never completed. True once the limit is reached.
    fn note_stall(&mut self) -> bool {
        self.stalled_frames = self.stalled_frames.saturating_add(1);
        self.stalled_frames >= MAX_STALLED_FRAMES
    }

    /// A Present frame completed normally.
    fn note_frame_completed(&mut self) {
        self.stalled_frames = 0;
    }

    /// A frame was abandoned for good because a surface could not be named.
    fn note_hole_frame(&mut self) -> bool {
        self.hole_frames = self.hole_frames.saturating_add(1);
        self.hole_frames >= MAX_HOLE_FRAMES
    }

    /// A frame was presented with every surface in place.
    fn note_clean_frame(&mut self) {
        self.hole_frames = 0;
    }

    /// The output buffers were (re)allocated. True when that keeps happening.
    fn note_buffer_rebuild(&mut self, now: Instant) -> bool {
        self.rebuilds
            .retain(|&at| now.saturating_duration_since(at) < BUFFER_REBUILD_WINDOW);
        self.rebuilds.push(now);
        self.rebuilds.len() > usize::from(MAX_BUFFER_REBUILDS)
    }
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

/// What the accumulated damage means for the next copy-mode frame.
enum FrameDamage {
    /// Everything that changed is off-screen: nothing to present.
    OffScreen,
    /// Paint and copy exactly these rectangles.
    Region(Area, Vec<Rectangle>),
    /// No damage was recorded (a structural change set `dirty`): repaint all.
    Full,
}

/// How the compositor hands frames to Present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PresentPolicy {
    /// Page flip while the driver allows it; switch to damage-limited copies
    /// when a flip is impossible or was downgraded.
    Auto,
    /// Always request page flips.
    Flip,
    /// Always use damage-limited copies.
    DamageCopy,
}

impl PresentPolicy {
    fn from_env() -> Self {
        match std::env::var("DWM_RS_PRESENT_MODE")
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
    /// Exact dimensions reported by the named Composite pixmap. During an
    /// interactive resize these can briefly differ from cached ConfigureNotify
    /// geometry, so rendering must use the pixmap's real dimensions.
    surface_width: u16,
    surface_height: u16,
    format: Pictformat,
    depth: u8,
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
    /// Failure counters that decide when the WM must rebuild the compositor.
    health: Health,
    /// Set when the compositor gave up on itself and wants to be rebuilt.
    failed: bool,
    /// Set after warning once that the server downgraded a requested flip.
    copy_fallback_warned: bool,
    /// Diagnostic override: ask Present for a copy instead of a flip.
    force_copy: bool,
    policy: PresentPolicy,
    /// Frames are rendered and copied only where something changed.
    copy_mode: bool,
    /// Back buffer that holds the persistent image in copy mode.
    copy_buffer: Option<usize>,
    /// Copy-mode frames presented since entering copy mode; drives the
    /// periodic page-flip recovery probe.
    copy_frames: u32,
    /// Serial of an outstanding flip-probe frame, if any.
    probe_serial: Option<u32>,
    /// Windows that were just resized: next repaint time and the index of the
    /// settle step that is due next.
    settling: HashMap<Window, (Instant, usize)>,
    /// XFixes is available, so partial update regions can be sent to Present.
    xfixes: bool,
    /// Sync >= 3.1 is available, so rendering can be fenced instead of stalled
    /// with a readback.
    fences: bool,
    /// Bounding box of everything that changed since the last frame.
    damage_area: Option<Area>,
    /// Precise damage rectangles, so a copy touches only what really changed.
    damage_rects: Vec<Area>,
    /// Too many rectangles: fall back to the bounding box.
    damage_overflow: bool,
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

        let force_copy = env_flag("DWM_RS_PRESENT_FORCE_COPY");

        let mut comp = Self {
            root,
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
            health: Health::default(),
            failed: false,
            copy_fallback_warned: false,
            force_copy,
            policy: PresentPolicy::from_env(),
            copy_mode: false,
            copy_buffer: None,
            copy_frames: 0,
            probe_serial: None,
            settling: HashMap::new(),
            xfixes: false,
            fences: false,
            damage_area: None,
            damage_rects: Vec::new(),
            damage_overflow: false,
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
            tracing::info!("Present copy mode forced by DWM_RS_PRESENT_FORCE_COPY");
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
        if self.health.note_buffer_rebuild(Instant::now()) {
            return Err(anyhow!(
                "output buffers were reallocated more than {MAX_BUFFER_REBUILDS} times in {} s",
                BUFFER_REBUILD_WINDOW.as_secs()
            ));
        }
        self.copy_buffer = None;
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

    /// Pick flip or damage-limited copy from the policy and the CRTC layout.
    fn choose_present_mode(&mut self, conn: &RustConnection) {
        match self.policy {
            PresentPolicy::Flip => {}
            PresentPolicy::DamageCopy => self.enter_copy_mode("DWM_RS_PRESENT_MODE requested it"),
            PresentPolicy::Auto => {
                if active_crtc_boxes(conn, self.root)
                    .is_some_and(|boxes| distinct_crtc_boxes(&boxes) > 1)
                {
                    self.enter_copy_mode("the screen spans several CRTCs, so a flip is impossible");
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
        self.copy_frames = 0;
        self.probe_serial = None;
        // The copy buffer must hold a complete image before partial updates
        // make sense, so the first copy-mode frame repaints everything.
        self.damage_everything();
        tracing::info!("Present damage-limited copy mode enabled: {reason}");
    }

    /// Leave damage-copy mode after a probe frame completed as a flip.
    fn exit_copy_mode(&mut self) {
        if !self.copy_mode {
            return;
        }
        self.copy_mode = false;
        self.copy_buffer = None;
        self.copy_frames = 0;
        self.probe_serial = None;
        self.damage_everything();
        tracing::info!("Present page flip recovered; leaving damage-limited copy mode");
    }

    /// Record that `area` (root coordinates) changed.
    fn add_damage(&mut self, area: Area) {
        self.damage_area = Some(match self.damage_area {
            Some(current) => current.union(area),
            None => area,
        });
        if !self.damage_overflow {
            self.damage_rects.push(area);
            if self.damage_rects.len() > MAX_DAMAGE_RECTS {
                // Too fragmented to be worth a large rectangle list; the
                // bounding box still covers everything that changed.
                self.damage_overflow = true;
                self.damage_rects.clear();
            }
        }
        self.dirty = true;
    }

    fn damage_everything(&mut self) {
        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        self.damage_area = Some(full);
        self.damage_rects.clear();
        self.damage_rects.push(full);
        self.damage_overflow = false;
        self.dirty = true;
    }

    /// Consume the accumulated damage, clipped to the current screen.
    fn take_damage(&mut self) -> FrameDamage {
        let Some(area) = self.damage_area.take() else {
            self.damage_rects.clear();
            self.damage_overflow = false;
            return FrameDamage::Full;
        };
        let raw = std::mem::take(&mut self.damage_rects);
        let overflow = std::mem::replace(&mut self.damage_overflow, false);
        let Some(area) = area.clamp(self.width, self.height) else {
            return FrameDamage::OffScreen;
        };
        let mut rects = Vec::new();
        if !overflow {
            for candidate in raw {
                if let Some(clamped) = candidate.clamp(self.width, self.height) {
                    rects.push(clamped.rectangle());
                }
            }
        }
        if rects.is_empty() {
            rects.push(area.rectangle());
        }
        FrameDamage::Region(area, rects)
    }

    /// Damage the on-screen rectangle of a top-level window, or everything
    /// when the window is not tracked.
    fn damage_window(&mut self, window: Window) {
        match self.windows.get(&window).map(WindowEntry::outer_area) {
            Some(area) => self.add_damage(area),
            None => self.damage_everything(),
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

    /// Update the cached size of a window that the WM just resized and drop
    /// the now-stale named pixmap.
    pub fn resize_window(
        &mut self,
        conn: &RustConnection,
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
                release_surface(conn, entry);
                let new = entry.outer_area();
                self.add_damage(old.union(new));
                self.begin_settle(window);
            }
        }
        self.dirty = true;
    }

    /// Schedule the follow-up repaints for a window whose size just changed.
    fn begin_settle(&mut self, window: Window) {
        let now = Instant::now();
        let first = now + RESIZE_SETTLE_STEPS[0];
        match self.settling.get_mut(&window) {
            Some((due, _step)) => {
                // Keep the existing repair sequence progressing during a
                // continuous drag; resetting to step 0 on every motion would
                // prevent the later Expose step from ever firing. Just make
                // sure a repair is due soon.
                if *due > first {
                    *due = first;
                }
            }
            None => {
                self.settling.insert(window, (first, 0));
            }
        }
    }

    /// How long the event loop may sleep before a settle repaint is due.
    pub fn settle_timeout(&self) -> Option<Duration> {
        if !self.active {
            return None;
        }
        let now = Instant::now();
        self.settling
            .values()
            .map(|(due, _)| due.saturating_duration_since(now))
            .min()
    }

    /// Re-name and repaint every window whose settle step is due.
    fn run_settle(&mut self, conn: &RustConnection) {
        if self.settling.is_empty() {
            return;
        }
        let now = Instant::now();
        let due: Vec<Window> = self
            .settling
            .iter()
            .filter(|(_, (when, _))| *when <= now)
            .map(|(&window, _)| window)
            .collect();
        for window in due {
            let Some((_, step)) = self.settling.remove(&window) else {
                continue;
            };
            if !self.windows.contains_key(&window) {
                continue;
            }
            if let Some(entry) = self.windows.get_mut(&window) {
                // Drop the named pixmap too: a surface taken mid-resize may be
                // an intermediate size the server has since replaced.
                release_surface(conn, entry);
                if let Err(error) = forget_contents_on_resize(conn, window) {
                    tracing::debug!(
                        window = window,
                        error = %error,
                        "could not restore Forget bit gravity during resize settle"
                    );
                }
                // Repainting what the client left in its pixmap cannot fix a
                // strip the client never drew (the padding beside a terminal's
                // cell grid, say): the stale pixels live in the window itself.
                // Ask the client to redraw everything with a synthetic Expose,
                // the same request a non-composited server makes for newly
                // exposed area. It changes no pixels by itself.
                if step >= 1 {
                    let event = ExposeEvent {
                        response_type: EXPOSE_EVENT,
                        sequence: 0,
                        window,
                        x: 0,
                        y: 0,
                        width: entry.w,
                        height: entry.h,
                        count: 0,
                    };
                    let _ = conn.send_event(false, window, EventMask::EXPOSURE, event);
                }
            }
            self.damage_window(window);
            self.dirty = true;
            if let Some(gap) = RESIZE_SETTLE_STEPS.get(step + 1) {
                self.settling.insert(window, (now + *gap, step + 1));
            }
        }
    }

    /// Feed one X event to the compositor. Call this exactly once per event:
    /// the grab loops observe events themselves and must hand them to the
    /// policy-only dispatcher afterwards, not back through `dispatch`.
    pub fn observe(&mut self, conn: &RustConnection, event: &Event) {
        if !self.active {
            return;
        }
        match event {
            Event::DamageNotify(e) => {
                if e.damage == self.root_damage || self.damage_index.contains_key(&e.damage) {
                    // Windows parked off-screen must not force a full render
                    // every refresh. Their damage still has to be subtracted
                    // so the watch re-arms when they return.
                    let visible = e.damage == self.root_damage
                        || self
                            .damage_index
                            .get(&e.damage)
                            .and_then(|window| self.windows.get(window))
                            .is_none_or(|entry| !entry.off_screen(self.width, self.height));

                    // In copy mode the exact damaged parts are fetched first:
                    // the event's `area` covers only what was damaged when the
                    // event was generated, and everything a client paints
                    // before this subtract would otherwise never be repainted.
                    let parts = self.subtract_damage(conn, e.damage);
                    if visible {
                        match parts {
                            Some(rects) if !rects.is_empty() => {
                                for rect in rects {
                                    self.record_damage(e.damage, rect);
                                }
                            }
                            _ => self.record_damage(e.damage, e.area),
                        }
                    }
                }
            }
            Event::PresentCompleteNotify(e) => {
                if e.serial == 0 {
                    // Initial NotifyMSC response: the presentation clock is
                    // known and the first frame may be scheduled.
                    self.msc_ready = true;
                } else {
                    if e.kind == present_proto::CompleteKind::PIXMAP {
                        if self.probe_serial == Some(e.serial) {
                            self.probe_serial = None;
                            if e.mode == present_proto::CompleteMode::FLIP {
                                self.exit_copy_mode();
                            }
                        }
                        let downgraded = matches!(
                            e.mode,
                            present_proto::CompleteMode::COPY
                                | present_proto::CompleteMode::SUBOPTIMAL_COPY
                        ) && !self.force_copy
                            && !self.copy_mode;
                        if downgraded && self.policy == PresentPolicy::Auto {
                            self.enter_copy_mode("the driver downgraded a page flip to a copy");
                        } else if downgraded && !self.copy_fallback_warned {
                            self.copy_fallback_warned = true;
                            tracing::warn!(
                                mode = ?e.mode,
                                "Present could not flip; frames are being copied"
                            );
                        }
                        tracing::debug!(
                            serial = e.serial,
                            msc = e.msc,
                            mode = ?e.mode,
                            "Present frame completed"
                        );
                        if e.mode == present_proto::CompleteMode::SKIP {
                            self.dirty = true;
                        }
                    }
                    if self.pending_serial == Some(e.serial) {
                        self.health.note_frame_completed();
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
                    self.damage_everything();
                    self.choose_present_mode(conn);
                    return;
                }
                if e.window == self.overlay {
                    return;
                }
                let tracked = self.windows.contains_key(&e.window);
                if tracked {
                    self.damage_window(e.window);
                }
                let mut settle = false;
                if let Some(entry) = self.windows.get_mut(&e.window) {
                    let resized =
                        entry.w != e.width || entry.h != e.height || entry.bw != e.border_width;
                    entry.x = e.x;
                    entry.y = e.y;
                    entry.w = e.width;
                    entry.h = e.height;
                    entry.bw = e.border_width;
                    if resized {
                        release_surface(conn, entry);
                        settle = true;
                    }
                }
                if settle {
                    self.begin_settle(e.window);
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
            // when the root size does not change (mirroring, cloning).
            Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => {
                self.choose_present_mode(conn);
                self.sync_needed = true;
                self.damage_everything();
            }
            // SelectionClear can be queued while rebuilding the compositor
            // after resume. Only the selection window owned by this instance
            // may disable it; an event for the previous, destroyed owner must
            // not tear down the freshly created compositor.
            Event::SelectionClear(e)
                if e.selection == self.cm_atom && e.owner == self.selection_window =>
            {
                tracing::warn!("another compositor took over; disabling the built-in one");
                self.shutdown(conn);
                present::set_compositor_active(false);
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
        } else if let Some(top) = self.top_level.get(&window).copied() {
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

    /// Render and present a frame if one is pending and a buffer is free.
    pub fn present_if_dirty(&mut self, conn: &RustConnection) {
        if !self.active {
            return;
        }
        // A frame that never completes must not block every later frame. Only
        // the pipeline slot is released here; a pixmap still marked busy is
        // never recycled, so this cannot hand the server a buffer it reads.
        if let Some(since) = self.pending_since {
            if since.elapsed() > PENDING_FRAME_TIMEOUT {
                tracing::warn!("Present did not complete a frame in 2 s; releasing the slot");
                self.pending_serial = None;
                self.pending_since = None;
                self.dirty = true;
                if self.health.note_stall() {
                    self.fail(conn, "Present stopped completing frames");
                    return;
                }
            }
        }
        self.run_settle(conn);
        if !self.dirty {
            return;
        }
        if let Err(err) = self.render(conn) {
            self.fail(conn, &format!("{err:#}"));
        }
    }

    /// True when the compositor shut itself down after a failure and the WM
    /// should rebuild it (with back-off). Another compositor taking over the
    /// selection is not a failure and never sets this.
    pub fn needs_restart(&self) -> bool {
        self.failed
    }

    /// Tear the compositor down after a fault and flag it for a rebuild.
    fn fail(&mut self, conn: &RustConnection, reason: &str) {
        tracing::warn!("compositor stopped, a rebuild is scheduled: {reason}");
        self.failed = true;
        self.shutdown(conn);
        present::set_compositor_active(false);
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

        // In copy mode, periodically probe whether page flips work again
        // (e.g. after a transient post-resume downgrade latched copy mode).
        // The probe renders a full frame and submits it as a flip; a FLIP
        // completion leaves copy mode (see the CompleteNotify handler).
        let flip_probe = flip_probe_due(
            self.copy_mode,
            self.policy == PresentPolicy::Auto,
            self.force_copy,
            self.copy_frames,
        );

        // Copy mode keeps one persistent image and updates it incrementally, so
        // it must wait for that single buffer; flip mode alternates two.
        let buffer_idx = if self.copy_mode && !flip_probe {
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
        let Some(buffer_idx) = buffer_idx else {
            return Ok(());
        };

        let full = Area::new(0, 0, u32::from(self.width), u32::from(self.height));
        let (region, rects) = if self.copy_mode && !flip_probe {
            match self.take_damage() {
                FrameDamage::OffScreen => {
                    self.dirty = false;
                    return Ok(());
                }
                FrameDamage::Region(area, rects) => (area, rects),
                FrameDamage::Full => (full, vec![full.rectangle()]),
            }
        } else {
            self.damage_area = None;
            self.damage_rects.clear();
            self.damage_overflow = false;
            (full, vec![full.rectangle()])
        };

        let children = if self.sync_needed {
            self.sync_needed = false;
            self.sync_tree(conn)?
        } else {
            self.children.clone()
        };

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
        let wait_fence = self.buffers[buffer_idx].fence;
        if wait_fence != x11rb::NONE {
            conn.sync_reset_fence(wait_fence)?;
            conn.sync_trigger_fence(wait_fence)?;
            conn.sync_await_fence(&[wait_fence])?;
        }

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
        let mut geometry_repaired = false;
        for &window in &children {
            if window == self.overlay || window == self.selection_window {
                continue;
            }
            let Some(entry) = self.windows.get_mut(&window) else {
                continue;
            };
            if !region.intersects(entry.outer_area()) {
                continue;
            }
            if entry.picture.is_none() {
                let old_geometry = (entry.x, entry.y, entry.w, entry.h, entry.bw);
                if create_surface(conn, window, entry).is_err() {
                    missing_surface = true;
                    continue;
                }
                // Composite allocates a new backing pixmap on resize. The
                // server's pixmap can get ahead of a queued ConfigureNotify,
                // so reconcile our cached geometry with the exact dimensions
                // returned for the named pixmap and retry with fresh damage.
                if old_geometry != (entry.x, entry.y, entry.w, entry.h, entry.bw) {
                    geometry_repaired = true;
                    // Do not draw with a clip region calculated from the stale
                    // dimensions. The next pass will rebuild a full-screen
                    // damage region and use the reconciled window extent.
                    continue;
                }
            }
            let Some(picture) = entry.picture else {
                continue;
            };
            let (width, height) = (entry.surface_width, entry.surface_height);
            if width == 0 || height == 0 {
                missing_surface = true;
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

        // A freshly named pixmap can expose the server's new size before the
        // corresponding ConfigureNotify has been consumed. Never present a
        // frame clipped with the old geometry: rebuild the damage region and
        // compose again using the reconciled dimensions.
        if geometry_repaired {
            self.damage_everything();
            self.dirty = true;
            return Ok(());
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

        if missing_surface {
            // Retries are exhausted: this frame goes out with a hole.
            if self.health.note_hole_frame() {
                self.fail(conn, "window surfaces keep failing to name");
                return Ok(());
            }
        } else {
            self.health.note_clean_frame();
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

        // `target_msc = 0` and `divisor = 0` ask Present for the next vertical
        // blank, calculated by the server from its own current clock. Passing
        // an absolute MSC derived from the last completion is subtly wrong: by
        // the time the request is processed a vblank may already have elapsed.
        let options = if self.force_copy || (self.copy_mode && !flip_probe) {
            PRESENT_OPTION_COPY
        } else {
            0
        };
        let covers_full = region.covers(self.width, self.height);
        let update = if self.copy_mode && !flip_probe {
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
        if flip_probe {
            self.probe_serial = Some(self.serial);
        } else if self.copy_mode {
            self.copy_frames = self.copy_frames.saturating_add(1);
        }
        self.hole_retries = 0;
        self.buffers[buffer_idx].serial = self.serial;
        self.buffers[buffer_idx].in_use = true;
        self.dirty = missing_surface;
        if missing_surface && self.copy_mode {
            self.add_damage(region);
        }
        Ok(())
    }

    /// Walk the whole window tree and synchronise damage watches and
    /// top-level surfaces with it.
    fn sync_tree(&mut self, conn: &RustConnection) -> Result<Vec<Window>> {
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

        self.children = root_children.clone();
        Ok(root_children)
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
        self.top_level.remove(&window);
        let _ = conn.damage_destroy(damage);
    }

    fn remove_window(&mut self, conn: &RustConnection, window: Window) {
        self.settling.remove(&window);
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
        self.copy_frames = 0;
        self.probe_serial = None;
        self.pending_serial = None;
        self.pending_since = None;
        self.hole_retries = 0;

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

    // Set this before reading or naming the backing pixmap. The WM's startup
    // scan runs before its compositor is constructed, so not every managed
    // window has necessarily gone through Wm::manage() with the compositor
    // active. Doing it here also covers override-redirect top-levels discovered
    // by the compositor itself.
    if let Err(error) = forget_contents_on_resize(conn, window) {
        tracing::debug!(
            window = window,
            error = %error,
            "could not set Forget bit gravity for composited window"
        );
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
        surface_width: 0,
        surface_height: 0,
        format,
        depth: geom.depth,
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

    // Do not derive the Render destination size from cached window attributes
    // while the user is resizing. ConfigureNotify can be queued behind pointer
    // motion, while Composite has already replaced the backing pixmap. Query
    // the named pixmap itself and use its authoritative dimensions.
    let pixmap_geometry = match conn.get_geometry(pixmap) {
        Ok(cookie) => match cookie.reply() {
            Ok(geometry) => geometry,
            Err(error) => {
                let _ = conn.free_pixmap(pixmap);
                return Err(error.into());
            }
        },
        Err(error) => {
            let _ = conn.free_pixmap(pixmap);
            return Err(error.into());
        }
    };

    if pixmap_geometry.width == 0 || pixmap_geometry.height == 0 {
        let _ = conn.free_pixmap(pixmap);
        return Err(anyhow!(
            "Composite returned an empty named pixmap for {window:#x}"
        ));
    }

    let picture = match conn.generate_id() {
        Ok(picture) => picture,
        Err(error) => {
            let _ = conn.free_pixmap(pixmap);
            return Err(error.into());
        }
    };
    let picture_result = conn
        .render_create_picture(picture, pixmap, entry.format, &CreatePictureAux::new())
        .map_err(anyhow::Error::from)
        .and_then(|cookie| cookie.check().map_err(anyhow::Error::from));
    if let Err(error) = picture_result {
        let _ = conn.free_pixmap(pixmap);
        return Err(error);
    }

    let (interior_width, interior_height) =
        interior_size_from_pixmap(pixmap_geometry.width, pixmap_geometry.height, entry.bw);
    if entry.w != interior_width || entry.h != interior_height {
        tracing::debug!(
            window = window,
            cached_width = entry.w,
            cached_height = entry.h,
            pixmap_width = pixmap_geometry.width,
            pixmap_height = pixmap_geometry.height,
            border_width = entry.bw,
            "reconciled window geometry with the resized Composite pixmap"
        );
        entry.w = interior_width;
        entry.h = interior_height;
    }

    entry.surface_width = pixmap_geometry.width;
    entry.surface_height = pixmap_geometry.height;
    entry.pixmap = Some(pixmap);
    entry.picture = Some(picture);
    Ok(())
}

/// Convert the server-reported named pixmap dimensions into the window's
/// interior size. Composite backing pixmaps include the window border.
fn interior_size_from_pixmap(width: u16, height: u16, border_width: u16) -> (u16, u16) {
    let border = border_width.saturating_mul(2);
    (
        width.saturating_sub(border).max(1),
        height.saturating_sub(border).max(1),
    )
}

/// Stop the server carrying a window's old pixels (border strips included)
/// into its resized backing pixmap. With `BitForget` nothing is retained and
/// the client has to repaint the whole window, which the settle repaints ask
/// for explicitly.
pub fn forget_contents_on_resize(conn: &RustConnection, window: Window) -> Result<()> {
    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().bit_gravity(Gravity::BIT_FORGET),
    )?
    .check()?;
    Ok(())
}

/// Queue Forget bit gravity before a WM-owned ConfigureWindow resize without
/// synchronously waiting for an X11 round trip. Requests on this connection
/// are processed in order, so the following ConfigureWindow sees the updated
/// attribute. This variant is used by interactive resize paths, which may run
/// at display refresh rate.
pub fn queue_forget_contents_on_resize(conn: &RustConnection, window: Window) -> Result<()> {
    conn.change_window_attributes(
        window,
        &ChangeWindowAttributesAux::new().bit_gravity(Gravity::BIT_FORGET),
    )?;
    Ok(())
}

/// Prepare a window that was already managed before the compositor started.
///
/// `Wm::new()` scans existing windows before `start_compositor()`, so those
/// windows miss the normal manage-time BitForget setup. Set the gravity now
/// and request a full repaint to erase border strips that may already have
/// been copied into the client's current backing pixmap.
pub fn prepare_existing_window_for_compositor(conn: &RustConnection, window: Window) -> Result<()> {
    forget_contents_on_resize(conn, window)?;

    let geometry = conn.get_geometry(window)?.reply()?;
    if geometry.width == 0 || geometry.height == 0 {
        return Ok(());
    }

    let expose = ExposeEvent {
        response_type: EXPOSE_EVENT,
        sequence: 0,
        window,
        x: 0,
        y: 0,
        width: geometry.width,
        height: geometry.height,
        count: 0,
    };
    conn.send_event(false, window, EventMask::EXPOSURE, expose)?
        .check()?;
    Ok(())
}

fn release_surface(conn: &RustConnection, entry: &mut WindowEntry) {
    if let Some(picture) = entry.picture.take() {
        let _ = conn.render_free_picture(picture);
    }
    if let Some(pixmap) = entry.pixmap.take() {
        let _ = conn.free_pixmap(pixmap);
    }
    entry.surface_width = 0;
    entry.surface_height = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_declares_failure_after_repeated_stalls_only() {
        let mut health = Health::default();
        assert!(!health.note_stall());
        assert!(!health.note_stall());
        health.note_frame_completed();
        assert!(!health.note_stall());
        assert!(!health.note_stall());
        assert!(health.note_stall());
    }

    #[test]
    fn health_hole_frames_reset_after_a_clean_frame() {
        let mut health = Health::default();
        for _ in 0..MAX_HOLE_FRAMES - 1 {
            assert!(!health.note_hole_frame());
        }
        health.note_clean_frame();
        for _ in 0..MAX_HOLE_FRAMES - 1 {
            assert!(!health.note_hole_frame());
        }
        assert!(health.note_hole_frame());
    }

    #[test]
    fn health_flags_runaway_buffer_allocation_but_not_a_slow_trickle() {
        let start = Instant::now();
        let mut fast = Health::default();
        let runaway = (0..=u32::from(MAX_BUFFER_REBUILDS))
            .map(|i| fast.note_buffer_rebuild(start + Duration::from_millis(u64::from(i))))
            .last();
        assert_eq!(runaway, Some(true));

        let mut slow = Health::default();
        for i in 0..20u64 {
            let at = start + BUFFER_REBUILD_WINDOW * (i as u32 + 1);
            assert!(!slow.note_buffer_rebuild(at));
        }
    }

    #[test]
    fn resize_settle_schedule_is_short_and_bounded() {
        let total: Duration = RESIZE_SETTLE_STEPS.iter().sum();
        assert!(total <= Duration::from_millis(500));
        assert!(RESIZE_SETTLE_STEPS.iter().all(|step| !step.is_zero()));
    }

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
    fn named_pixmap_dimensions_reconcile_interior_and_border() {
        assert_eq!(interior_size_from_pixmap(642, 482, 1), (640, 480));
        assert_eq!(interior_size_from_pixmap(640, 480, 0), (640, 480));
        assert_eq!(interior_size_from_pixmap(1, 1, 2), (1, 1));
    }

    #[test]
    fn named_pixmap_render_size_uses_server_dimensions() {
        // A resize may update the Composite pixmap before cached WM geometry.
        // The render source must use the named pixmap's actual size.
        let server_size = (803_u16, 603_u16);
        let cached_window_size = (800_u16, 600_u16);
        let border_width = 1_u16;
        assert_ne!(
            server_size,
            (
                cached_window_size.0 + border_width * 2,
                cached_window_size.1 + border_width * 2
            )
        );
        assert_eq!(
            interior_size_from_pixmap(server_size.0, server_size.1, border_width),
            (801, 601)
        );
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
    fn flip_probe_fires_periodically_only_in_auto_copy_mode() {
        assert!(!flip_probe_due(true, true, false, 0));
        assert!(!flip_probe_due(true, true, false, 1));
        assert!(!flip_probe_due(
            true,
            true,
            false,
            COPY_FLIP_PROBE_INTERVAL - 1
        ));
        assert!(flip_probe_due(true, true, false, COPY_FLIP_PROBE_INTERVAL));
        assert!(flip_probe_due(
            true,
            true,
            false,
            COPY_FLIP_PROBE_INTERVAL * 2
        ));
        // Explicit flip/copy policies and forced copy never probe.
        assert!(!flip_probe_due(
            true,
            false,
            false,
            COPY_FLIP_PROBE_INTERVAL
        ));
        assert!(!flip_probe_due(true, true, true, COPY_FLIP_PROBE_INTERVAL));
        // Not in copy mode there is nothing to recover from.
        assert!(!flip_probe_due(
            false,
            true,
            false,
            COPY_FLIP_PROBE_INTERVAL
        ));
    }

    #[test]
    fn present_copy_option_matches_the_protocol_bit() {
        // PresentOptionCopy is 2; Async is 1. Requesting the wrong bit would
        // silently ask for an asynchronous (tearing) presentation.
        assert_eq!(PRESENT_OPTION_COPY, 2);
    }
}
