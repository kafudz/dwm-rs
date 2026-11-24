//! Compile-time configuration mirroring the upstream `config.def.h`.

use crate::keys::{
    Action, ButtonBinding, Click, KeyBinding, CONTROL, MODKEY, SHIFT, XF86_AUDIO_LOWER_VOLUME,
    XF86_AUDIO_MUTE, XF86_AUDIO_RAISE_VOLUME, XF86_MON_BRIGHTNESS_DOWN, XF86_MON_BRIGHTNESS_UP,
    XK_0, XK_1, XK_2, XK_3, XK_4, XK_5, XK_6, XK_7, XK_8, XK_9, XK_B, XK_COMMA, XK_D, XK_F, XK_H,
    XK_I, XK_J, XK_K, XK_L, XK_M, XK_O, XK_P, XK_PERIOD, XK_PRINT, XK_Q, XK_R, XK_RETURN, XK_SPACE,
    XK_T, XK_TAB, XK_V, XK_Z,
};
use crate::layout::LayoutKind;
use crate::rules::Rule;
use crate::util::NUM_TAGS;

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

const GRAY1: u32 = rgb(0x12, 0x13, 0x14);
const GRAY2: u32 = rgb(0x44, 0x44, 0x44);
const GRAY3: u32 = rgb(0xbb, 0xbb, 0xbb);
const GRAY4: u32 = rgb(0xee, 0xee, 0xee);
const CYAN: u32 = rgb(0x00, 0x55, 0x77);

const VOL_UP: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "+5%"];
const VOL_DOWN: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "-5%"];
const VOL_MUTE: &[&str] = &["pactl", "set-sink-mute", "@DEFAULT_SINK@", "toggle"];
const BRIGHTER: &[&str] = &["brightnessctl", "set", "10%+"];
const DIMMER: &[&str] = &["brightnessctl", "set", "10%-"];
const TERM: &[&str] = &["st"];

// Upstream `config.h` commands, kept byte-for-byte so key bindings behave the
// same as the C fork. `dmenumon` is written by `spawn()` for `DMENU`; the
// current config does not pass it to dmenu, but the command shape is preserved.
pub const DMENU: &[&str] = &[
    "dmenu_run",
    "-C",
    "-i",
    "-L",
    "-R",
    "-l",
    "10",
    "-pp",
    "30",
    "-ip",
    "30",
    "-z",
    "400",
    "-y",
    "30",
    "-x",
    "760",
    "-bw",
    "1",
    "-nb",
    "#101113",
];
pub const DMENU_DESKTOP: &[&str] = &[
    "dmenu_apps",
    "-C",
    "-i",
    "-L",
    "-R",
    "-l",
    "10",
    "-pp",
    "30",
    "-ip",
    "30",
    "-z",
    "400",
    "-y",
    "30",
    "-x",
    "760",
    "-bw",
    "1",
    "-nb",
    "#101113",
];
const SYSMENU: &[&str] = &["sysmenu"];
const SCREENSHOT: &[&str] = &["/bin/sh", "-c", "$HOME/bin/screenshot.sh"];
const SCREENSHOT_SEL: &[&str] = &["/bin/sh", "-c", "$HOME/bin/screenshotsel.sh"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub norm_fg: u32,
    pub norm_bg: u32,
    pub norm_border: u32,
    pub sel_fg: u32,
    pub sel_bg: u32,
    pub sel_border: u32,
}

pub struct Config {
    pub border_px: u16,
    pub snap: i32,
    pub show_bar: bool,
    pub top_bar: bool,
    /// 0 means "font height + 2", as upstream.
    pub bar_height: u32,
    /// Gap between the status area and the tag/layout area.
    pub status_gap: u32,
    /// Fontconfig pattern, parsed like upstream's Xft font string.
    pub font: &'static str,
    pub colors: Colors,
    pub tags: [&'static str; NUM_TAGS],
    pub rules: &'static [Rule],
    pub layouts: &'static [LayoutKind],
    pub master_factor: f32,
    pub master_count: usize,
    pub resize_hints: bool,
    pub lock_fullscreen: bool,
    pub focus_follows_mouse: bool,
    /// Throttle for interactive move/resize, in events per second.
    pub refresh_rate: u32,
    pub show_systray: bool,
    /// `None` means "follow the selected monitor"; `Some(n)` pins to monitor n.
    pub systray_pinning: Option<usize>,
    pub systray_on_left: bool,
    pub systray_spacing: u32,
    pub systray_icon_size: u32,
    pub systray_pinning_fail_first: bool,
    pub keys: &'static [KeyBinding],
    pub buttons: &'static [ButtonBinding],
}

/// Tag keys follow upstream's `TAGKEYS` macro exactly.
#[cfg(test)]
const fn tag_keys(tag: usize) -> [KeyBinding; 4] {
    let bit = 1u32 << tag;
    let key = XK_1 + tag as u32;
    [
        KeyBinding {
            mods: MODKEY,
            key,
            action: Action::ViewTag(bit),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key,
            action: Action::ToggleViewTag(bit),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key,
            action: Action::Tag(bit),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key,
            action: Action::ToggleTag(bit),
        },
    ]
}

pub const DEFAULT_CONFIG: Config = Config {
    border_px: 1,
    snap: 32,
    show_bar: true,
    top_bar: true,
    bar_height: 29,
    status_gap: 12,
    font: "JetBrainsMono Nerd Font:size=12",
    colors: Colors {
        norm_fg: GRAY3,
        norm_bg: GRAY1,
        norm_border: GRAY2,
        sel_fg: GRAY4,
        sel_bg: CYAN,
        sel_border: CYAN,
    },
    tags: ["1", "2", "3", "4", "5", "6", "7", "8", "9"],
    rules: &[
        Rule {
            class: Some("mpv"),
            instance: None,
            title: None,
            tags: 0,
            floating: true,
            monitor: None,
        },
        Rule {
            class: Some("Firefox"),
            instance: None,
            title: Some("Firefox Preferences"),
            tags: 0,
            floating: false,
            monitor: None,
        },
        // dwmstatus popups place themselves under their panel segment.
        Rule {
            class: Some("dwmstatus-popup"),
            instance: None,
            title: None,
            tags: 0,
            floating: true,
            monitor: None,
        },
    ],
    layouts: &[LayoutKind::Tile, LayoutKind::Floating, LayoutKind::Monocle],
    master_factor: 0.50,
    master_count: 1,
    resize_hints: false,
    lock_fullscreen: true,
    focus_follows_mouse: false,
    refresh_rate: 60,
    show_systray: true,
    systray_pinning: None,
    systray_on_left: true,
    systray_spacing: 8,
    systray_icon_size: 16,
    systray_pinning_fail_first: true,
    keys: &[
        // Media keys.
        KeyBinding {
            mods: 0,
            key: XF86_MON_BRIGHTNESS_DOWN,
            action: Action::Spawn(DIMMER),
        },
        KeyBinding {
            mods: 0,
            key: XF86_MON_BRIGHTNESS_UP,
            action: Action::Spawn(BRIGHTER),
        },
        KeyBinding {
            mods: 0,
            key: XF86_AUDIO_RAISE_VOLUME,
            action: Action::Spawn(VOL_UP),
        },
        KeyBinding {
            mods: 0,
            key: XF86_AUDIO_LOWER_VOLUME,
            action: Action::Spawn(VOL_DOWN),
        },
        KeyBinding {
            mods: 0,
            key: XF86_AUDIO_MUTE,
            action: Action::Spawn(VOL_MUTE),
        },
        // Programs and window commands, in upstream `config.h` order.
        KeyBinding {
            mods: MODKEY,
            key: XK_P,
            action: Action::Spawn(DMENU_DESKTOP),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_V,
            action: Action::Spawn(SYSMENU),
        },
        KeyBinding {
            mods: 0,
            key: XK_PRINT,
            action: Action::Spawn(SCREENSHOT),
        },
        KeyBinding {
            mods: SHIFT,
            key: XK_PRINT,
            action: Action::Spawn(SCREENSHOT_SEL),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_O,
            action: Action::Spawn(DMENU),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_RETURN,
            action: Action::Spawn(TERM),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_B,
            action: Action::ToggleBar,
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_J,
            action: Action::FocusStack(1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_K,
            action: Action::FocusStack(-1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_I,
            action: Action::IncNmMaster(1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_D,
            action: Action::IncNmMaster(-1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_H,
            action: Action::SetMFact(-0.05),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_L,
            action: Action::SetMFact(0.05),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_Z,
            action: Action::Zoom,
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_TAB,
            action: Action::ViewTag(0),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_Q,
            action: Action::KillClient,
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_T,
            action: Action::SetLayout(0),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_F,
            action: Action::SetLayout(1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_M,
            action: Action::SetLayout(2),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_SPACE,
            action: Action::NextLayout,
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_SPACE,
            action: Action::ToggleFloating,
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_0,
            action: Action::ViewTag(!0),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_0,
            action: Action::Tag(!0),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_COMMA,
            action: Action::FocusMon(-1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_PERIOD,
            action: Action::FocusMon(1),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_COMMA,
            action: Action::TagMon(-1),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_PERIOD,
            action: Action::TagMon(1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_R,
            action: Action::Refresh,
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_R,
            action: Action::Restart,
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_Q,
            action: Action::Quit,
        },
        // TAGKEYS for tags 1..9 (four bindings each).
        KeyBinding {
            mods: MODKEY,
            key: XK_1,
            action: Action::ViewTag(1 << 0),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_1,
            action: Action::ToggleViewTag(1 << 0),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_1,
            action: Action::Tag(1 << 0),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_1,
            action: Action::ToggleTag(1 << 0),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_2,
            action: Action::ViewTag(1 << 1),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_2,
            action: Action::ToggleViewTag(1 << 1),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_2,
            action: Action::Tag(1 << 1),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_2,
            action: Action::ToggleTag(1 << 1),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_3,
            action: Action::ViewTag(1 << 2),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_3,
            action: Action::ToggleViewTag(1 << 2),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_3,
            action: Action::Tag(1 << 2),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_3,
            action: Action::ToggleTag(1 << 2),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_4,
            action: Action::ViewTag(1 << 3),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_4,
            action: Action::ToggleViewTag(1 << 3),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_4,
            action: Action::Tag(1 << 3),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_4,
            action: Action::ToggleTag(1 << 3),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_5,
            action: Action::ViewTag(1 << 4),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_5,
            action: Action::ToggleViewTag(1 << 4),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_5,
            action: Action::Tag(1 << 4),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_5,
            action: Action::ToggleTag(1 << 4),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_6,
            action: Action::ViewTag(1 << 5),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_6,
            action: Action::ToggleViewTag(1 << 5),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_6,
            action: Action::Tag(1 << 5),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_6,
            action: Action::ToggleTag(1 << 5),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_7,
            action: Action::ViewTag(1 << 6),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_7,
            action: Action::ToggleViewTag(1 << 6),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_7,
            action: Action::Tag(1 << 6),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_7,
            action: Action::ToggleTag(1 << 6),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_8,
            action: Action::ViewTag(1 << 7),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_8,
            action: Action::ToggleViewTag(1 << 7),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_8,
            action: Action::Tag(1 << 7),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_8,
            action: Action::ToggleTag(1 << 7),
        },
        KeyBinding {
            mods: MODKEY,
            key: XK_9,
            action: Action::ViewTag(1 << 8),
        },
        KeyBinding {
            mods: MODKEY | CONTROL,
            key: XK_9,
            action: Action::ToggleViewTag(1 << 8),
        },
        KeyBinding {
            mods: MODKEY | SHIFT,
            key: XK_9,
            action: Action::Tag(1 << 8),
        },
        KeyBinding {
            mods: MODKEY | CONTROL | SHIFT,
            key: XK_9,
            action: Action::ToggleTag(1 << 8),
        },
    ],
    buttons: &[
        ButtonBinding {
            click: Click::LayoutSymbol,
            mods: 0,
            button: 1,
            action: Action::NextLayout,
        },
        ButtonBinding {
            click: Click::LayoutSymbol,
            mods: 0,
            button: 3,
            action: Action::SetLayout(2),
        },
        ButtonBinding {
            click: Click::WinTitle,
            mods: 0,
            button: 2,
            action: Action::Zoom,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 1,
            action: Action::MoveMouse,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 2,
            action: Action::ToggleFloating,
        },
        ButtonBinding {
            click: Click::ClientWin,
            mods: MODKEY,
            button: 3,
            action: Action::ResizeMouse,
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 1,
            action: Action::ViewTag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: 0,
            button: 3,
            action: Action::ToggleViewTag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: MODKEY,
            button: 1,
            action: Action::Tag(0),
        },
        ButtonBinding {
            click: Click::TagBar,
            mods: MODKEY,
            button: 3,
            action: Action::ToggleTag(0),
        },
    ],
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_matches_upstream_structure() {
        assert_eq!(DEFAULT_CONFIG.layouts.len(), 3);
        assert_eq!(DEFAULT_CONFIG.tags.len(), NUM_TAGS);
        assert_eq!(DEFAULT_CONFIG.border_px, 1);
        assert_eq!(DEFAULT_CONFIG.master_factor, 0.50);
        assert_eq!(DEFAULT_CONFIG.refresh_rate, 60);
        assert_eq!(DEFAULT_CONFIG.rules.len(), 3);
        assert!(DEFAULT_CONFIG
            .rules
            .iter()
            .any(|r| r.class == Some("dwmstatus-popup") && r.floating));
        assert!(!DEFAULT_CONFIG.keys.is_empty());
        assert!(!DEFAULT_CONFIG.buttons.is_empty());
    }

    #[test]
    fn tag_keys_are_complete() {
        for tag in 0..NUM_TAGS {
            let keys = tag_keys(tag);
            assert_eq!(keys[0].action, Action::ViewTag(1 << tag));
            assert_eq!(keys[1].action, Action::ToggleViewTag(1 << tag));
            assert_eq!(keys[2].action, Action::Tag(1 << tag));
            assert_eq!(keys[3].action, Action::ToggleTag(1 << tag));
            for k in keys {
                assert_eq!(k.key, XK_1 + tag as u32);
            }
        }
    }
}
