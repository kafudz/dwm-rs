//! Compile-time configuration mirroring the upstream `config.def.h`.

use crate::keys::{
    Action, ButtonBinding, Click, KeyBinding, MenuMode, CONTROL, MODKEY, SHIFT,
    XF86_AUDIO_LOWER_VOLUME, XF86_AUDIO_MUTE, XF86_AUDIO_RAISE_VOLUME, XF86_MON_BRIGHTNESS_DOWN,
    XF86_MON_BRIGHTNESS_UP, XK_0, XK_1, XK_B, XK_COMMA, XK_F, XK_H, XK_J, XK_K, XK_L, XK_M, XK_O,
    XK_P, XK_PERIOD, XK_Q, XK_R, XK_RETURN, XK_SPACE, XK_T, XK_TAB, XK_Z,
};
use crate::layout::LayoutKind;
use crate::rules::Rule;
use crate::util::{ALL_TAGS, NUM_TAGS};

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

// Omarchy's default theme (Tokyo Night): a flat dark surface, soft blue-grey
// text and a single blue accent. Everything else in the UI is derived from
// these four colours, so changing them re-themes the bar and every popup.
const BACKGROUND: u32 = rgb(0x1a, 0x1b, 0x26);
const FOREGROUND: u32 = rgb(0xa9, 0xb1, 0xd6);
const MUTED: u32 = rgb(0x44, 0x4b, 0x6a);
const ACCENT: u32 = rgb(0x7a, 0xa2, 0xf7);
/// Brighter text for titles, headers and the text being typed.
const BRIGHT: u32 = rgb(0xc0, 0xca, 0xf5);

const VOL_UP: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "+5%"];
const VOL_DOWN: &[&str] = &["pactl", "set-sink-volume", "@DEFAULT_SINK@", "-5%"];
const VOL_MUTE: &[&str] = &["pactl", "set-sink-mute", "@DEFAULT_SINK@", "toggle"];
const BRIGHTER: &[&str] = &["brightnessctl", "set", "10%+"];
const DIMMER: &[&str] = &["brightnessctl", "set", "10%-"];
const TERM: &[&str] = &["st"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colors {
    pub norm_fg: u32,
    pub norm_bg: u32,
    pub norm_border: u32,
    pub sel_fg: u32,
    /// Text drawn on top of an accent fill (selected rows, today's date).
    pub accent_fg: u32,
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
    /// Fontconfig pattern for workspace/tag numbers. Empty inherits `font`.
    pub workspace_font: &'static str,
    /// Pixel size for the workspace/tag labels. `None` uses the size in
    /// `workspace_font` (or `font` when `workspace_font` is empty).
    pub workspace_font_size: Option<f32>,
    /// Fontconfig pattern for the tile/float/monocle layout icons in the bar.
    /// Empty inherits `font`.
    pub layout_font: &'static str,
    pub colors: Colors,
    pub tags: [&'static str; NUM_TAGS],
    pub rules: &'static [Rule],
    /// `WM_CLASS` instance or class names of popup windows that close on a
    /// click outside them, such as a menu window of your own. Empty by default.
    pub dismiss_classes: &'static [&'static str],
    pub layouts: &'static [LayoutKind],
    /// Share of the width taken by the left column of the clockwise layout
    /// (0.50 gives equal columns).
    pub master_factor: f32,
    /// Kept for per-tag state and `IncNmMaster`; the clockwise layout ignores it.
    pub master_count: usize,
    pub resize_hints: bool,
    pub lock_fullscreen: bool,
    pub focus_follows_mouse: bool,
    /// Throttle for interactive move/resize, in events per second.
    pub refresh_rate: u32,
    pub show_systray: bool,
    /// `None` means "follow the selected monitor"; `Some(n)` pins to monitor n.
    pub systray_pinning: Option<usize>,
    /// Place the tray immediately before the right-side network icon cluster.
    /// When false, pin the tray to the far right and shrink the bar window.
    pub systray_before_network: bool,
    /// Internal spacing between tray icons and the tray window edges.
    pub systray_spacing: u32,
    /// Gap between the systray and the right-side network/system icon cluster.
    pub systray_network_gap: u32,
    pub systray_icon_size: u32,
    pub systray_pinning_fail_first: bool,
    pub keys: &'static [KeyBinding],
    pub buttons: &'static [ButtonBinding],
}

const BASE_KEYS: &[KeyBinding] = &[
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
    // Programs and window commands, in upstream `config.h` order. The two
    // Mod+P and Mod+O open the built-in Rust menu; no dmenu binary is needed.
    KeyBinding {
        mods: MODKEY,
        key: XK_P,
        action: Action::Menu(MenuMode::Apps),
    },
    KeyBinding {
        mods: MODKEY,
        key: XK_O,
        action: Action::Menu(MenuMode::Commands),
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
        action: Action::ViewTag(ALL_TAGS),
    },
    KeyBinding {
        mods: MODKEY | SHIFT,
        key: XK_0,
        action: Action::Tag(ALL_TAGS),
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
];

/// Tag keys follow upstream's `TAGKEYS` macro exactly.
pub const fn tag_keys(tag: usize) -> [KeyBinding; 4] {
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

const fn build_all_keys() -> [KeyBinding; BASE_KEYS.len() + NUM_TAGS * 4] {
    let mut out = [KeyBinding {
        mods: 0,
        key: 0,
        action: Action::Quit,
    }; BASE_KEYS.len() + NUM_TAGS * 4];
    let mut i = 0;
    while i < BASE_KEYS.len() {
        out[i] = BASE_KEYS[i];
        i += 1;
    }
    let mut tag = 0;
    while tag < NUM_TAGS {
        let tk = tag_keys(tag);
        let mut j = 0;
        while j < 4 {
            out[i] = tk[j];
            i += 1;
            j += 1;
        }
        tag += 1;
    }
    out
}

const ALL_KEYS: [KeyBinding; BASE_KEYS.len() + NUM_TAGS * 4] = build_all_keys();

pub const DEFAULT_CONFIG: Config = Config {
    border_px: 2,
    snap: 32,
    show_bar: true,
    top_bar: true,
    bar_height: 32,
    status_gap: 6,
    font: "Iosevka Nerd Font:size=16",
    workspace_font: "Iosevka Nerd Font:size=16",
    workspace_font_size: None,
    layout_font: "Iosevka Nerd Font:size=16",
    colors: Colors {
        norm_fg: FOREGROUND,
        norm_bg: BACKGROUND,
        norm_border: MUTED,
        sel_fg: BRIGHT,
        accent_fg: BACKGROUND,
        sel_bg: ACCENT,
        sel_border: ACCENT,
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
    ],
    dismiss_classes: &[],
    layouts: &[
        LayoutKind::Clockwise,
        LayoutKind::Floating,
        LayoutKind::Monocle,
    ],
    master_factor: 0.50,
    master_count: 1,
    resize_hints: false,
    lock_fullscreen: true,
    focus_follows_mouse: false,
    refresh_rate: 60,
    show_systray: true,
    systray_pinning: None,
    systray_before_network: true,
    systray_spacing: 16,
    systray_network_gap: 10,
    systray_icon_size: 16,
    systray_pinning_fail_first: true,
    keys: &ALL_KEYS,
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
            click: Click::Clock,
            mods: 0,
            button: 1,
            action: Action::Calendar,
        },
        ButtonBinding {
            click: Click::Network,
            mods: 0,
            button: 1,
            action: Action::Network,
        },
        ButtonBinding {
            click: Click::Volume,
            mods: 0,
            button: 1,
            action: Action::Volume,
        },
        ButtonBinding {
            click: Click::Brightness,
            mods: 0,
            button: 1,
            action: Action::Brightness,
        },
        ButtonBinding {
            click: Click::Battery,
            mods: 0,
            button: 1,
            action: Action::Battery,
        },
        ButtonBinding {
            click: Click::Power,
            mods: 0,
            button: 1,
            action: Action::Power,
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
        assert_eq!(DEFAULT_CONFIG.border_px, 2);
        assert_eq!(DEFAULT_CONFIG.master_factor, 0.50);
        assert_eq!(DEFAULT_CONFIG.refresh_rate, 60);
        assert_eq!(DEFAULT_CONFIG.font, "Iosevka Nerd Font:size=16");
        assert_eq!(DEFAULT_CONFIG.workspace_font, "Iosevka Nerd Font:size=16");
        assert_eq!(DEFAULT_CONFIG.workspace_font_size, None);
        assert_eq!(DEFAULT_CONFIG.layout_font, "Iosevka Nerd Font:size=16");
        assert_eq!(DEFAULT_CONFIG.rules.len(), 2);
        assert!(!DEFAULT_CONFIG.keys.is_empty());
        assert!(!DEFAULT_CONFIG.buttons.is_empty());
    }

    #[test]
    fn spawn_commands_have_no_stray_whitespace() {
        // A trailing space in argv[0] makes exec() fail to find the binary.
        for argv in [VOL_UP, VOL_DOWN, VOL_MUTE, BRIGHTER, DIMMER, TERM] {
            assert!(!argv.is_empty());
            assert!(!argv[0].starts_with(' ') && !argv[0].ends_with(' '));
        }
    }

    #[test]
    fn palette_is_omarchy_tokyo_night() {
        let c = DEFAULT_CONFIG.colors;
        assert_eq!(c.norm_bg, 0x001a_1b26);
        assert_eq!(c.norm_fg, 0x00a9_b1d6);
        assert_eq!(c.sel_bg, 0x007a_a2f7);
        // Text on the accent colour must be the dark surface, not the accent.
        assert_eq!(c.accent_fg, c.norm_bg);
    }

    #[test]
    fn clicking_the_clock_opens_the_calendar() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Clock && b.button == 1 && b.mods == 0 && b.action == Action::Calendar
        }));
    }

    #[test]
    fn clicking_the_network_label_opens_the_popup() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Network && b.button == 1 && b.mods == 0 && b.action == Action::Network
        }));
    }

    #[test]
    fn each_status_icon_opens_its_own_popup() {
        for (click, action) in [
            (Click::Volume, Action::Volume),
            (Click::Brightness, Action::Brightness),
            (Click::Battery, Action::Battery),
        ] {
            assert!(DEFAULT_CONFIG
                .buttons
                .iter()
                .any(|b| b.click == click && b.button == 1 && b.mods == 0 && b.action == action));
        }
    }

    #[test]
    fn clicking_the_power_button_opens_the_system_popup() {
        assert!(DEFAULT_CONFIG.buttons.iter().any(|b| {
            b.click == Click::Power && b.button == 1 && b.mods == 0 && b.action == Action::Power
        }));
    }

    #[test]
    fn restart_is_alt_shift_r() {
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY | SHIFT
                && binding.key == XK_R
                && matches!(binding.action, Action::Restart)
        }));
    }

    #[test]
    fn dmenu_keys_open_the_native_menu() {
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_P
                && matches!(binding.action, Action::Menu(MenuMode::Apps))
        }));
        assert!(DEFAULT_CONFIG.keys.iter().any(|binding| {
            binding.mods == MODKEY
                && binding.key == XK_O
                && matches!(binding.action, Action::Menu(MenuMode::Commands))
        }));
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
