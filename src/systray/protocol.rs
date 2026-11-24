//! XEmbed / XSystemTray constants. Pure data, no unsafe.

pub const SYSTEM_TRAY_REQUEST_DOCK: u32 = 0;
pub const SYSTEM_TRAY_BEGIN_MESSAGE: u32 = 1;
pub const SYSTEM_TRAY_CANCEL_MESSAGE: u32 = 2;

pub const XEMBED_EMBEDDED_NOTIFY: u32 = 0;
pub const XEMBED_WINDOW_ACTIVATE: u32 = 1;
pub const XEMBED_WINDOW_DEACTIVATE: u32 = 2;
pub const XEMBED_REQUEST_FOCUS: u32 = 3;
pub const XEMBED_FOCUS_IN: u32 = 4;
pub const XEMBED_FOCUS_OUT: u32 = 5;

pub const XEMBED_MAPPED: u32 = 1 << 0;

pub const XEMBED_VERSION: u32 = 0;