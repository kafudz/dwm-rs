use crate::keys::{Action, KeyBinding};
use crate::layout::LayoutId;
use crate::monitor::NUM_TAGS;
use crate::rules::Rule;

pub const MODKEY: u16 = 1 << 6; // Mod4 (Super)
pub const SHIFT:  u16 = 1 << 0;
pub const NUM_LOCK:   u16 = 1 << 4;
pub const CAPS_LOCK:  u16 = 1 << 1;

#[derive(Debug, Clone, Copy)]
pub struct Gaps {
    pub inner_h: u32,
    pub inner_v: u32,
    pub outer_h: u32,
    pub outer_v: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Colors {
    pub fg_normal: u32,
    pub bg_normal: u32,
    pub fg_selected: u32,
    pub bg_selected: u32,
    pub bar_bg: u32,
    pub border_focused: u32,
    pub border_unfocused: u32,
}

pub struct Config {
    pub border_px: u16,
    pub gaps: Gaps,
    pub tags: [&'static str; NUM_TAGS],
    pub keys: &'static [KeyBinding],
    pub rules: &'static [Rule],
    pub colors: Colors,
}

// Raw keysym values. Mod4+<key>. Lowercase letters.
const K_T: u32 = 0x0074;
const K_F: u32 = 0x0066;
const K_M: u32 = 0x006d;
const K_S: u32 = 0x0073;
const K_E: u32 = 0x0065;
const K_Q: u32 = 0x0071;
const K_C: u32 = 0x0063;
const K_J: u32 = 0x006a;
const K_K: u32 = 0x006b;
const K_H: u32 = 0x0068;
const K_L: u32 = 0x006c;
const K_SPACE: u32 = 0x0020;
const K_1: u32 = 0x0031;
const K_2: u32 = 0x0032;
const K_3: u32 = 0x0033;
const K_4: u32 = 0x0034;
const K_5: u32 = 0x0035;
const K_6: u32 = 0x0036;
const K_7: u32 = 0x0037;
const K_8: u32 = 0x0038;
const K_9: u32 = 0x0039;

pub const DEFAULT_CONFIG: Config = Config {
    border_px: 2,
    gaps: Gaps { inner_h: 0, inner_v: 0, outer_h: 0, outer_v: 0 },
    tags: ["1", "2", "3", "4", "5", "6", "7", "8", "9"],
    keys: &[
        KeyBinding { mods: MODKEY, key: K_T, action: Action::SetLayout(LayoutId::Tile) },
        KeyBinding { mods: MODKEY, key: K_M, action: Action::SetLayout(LayoutId::Monocle) },
        KeyBinding { mods: MODKEY, key: K_F, action: Action::SetLayout(LayoutId::Floating) },
        KeyBinding { mods: MODKEY, key: K_SPACE, action: Action::NextLayout },
        KeyBinding { mods: MODKEY, key: K_J, action: Action::FocusNext },
        KeyBinding { mods: MODKEY, key: K_K, action: Action::FocusPrev },
        KeyBinding { mods: MODKEY, key: K_H, action: Action::IncMaster },
        KeyBinding { mods: MODKEY, key: K_L, action: Action::DecMaster },
        KeyBinding { mods: MODKEY, key: K_S, action: Action::ToggleFloating },
        KeyBinding { mods: MODKEY, key: K_E, action: Action::ToggleFullscreen },
        KeyBinding { mods: MODKEY | SHIFT, key: K_Q, action: Action::Quit },
        KeyBinding { mods: MODKEY | SHIFT, key: K_C, action: Action::KillClient },
        KeyBinding { mods: MODKEY, key: K_1, action: Action::ViewTag(0) },
        KeyBinding { mods: MODKEY, key: K_2, action: Action::ViewTag(1) },
        KeyBinding { mods: MODKEY, key: K_3, action: Action::ViewTag(2) },
        KeyBinding { mods: MODKEY, key: K_4, action: Action::ViewTag(3) },
        KeyBinding { mods: MODKEY, key: K_5, action: Action::ViewTag(4) },
        KeyBinding { mods: MODKEY, key: K_6, action: Action::ViewTag(5) },
        KeyBinding { mods: MODKEY, key: K_7, action: Action::ViewTag(6) },
        KeyBinding { mods: MODKEY, key: K_8, action: Action::ViewTag(7) },
        KeyBinding { mods: MODKEY, key: K_9, action: Action::ViewTag(8) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_1, action: Action::SendToTag(0) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_2, action: Action::SendToTag(1) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_3, action: Action::SendToTag(2) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_4, action: Action::SendToTag(3) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_5, action: Action::SendToTag(4) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_6, action: Action::SendToTag(5) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_7, action: Action::SendToTag(6) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_8, action: Action::SendToTag(7) },
        KeyBinding { mods: MODKEY | SHIFT, key: K_9, action: Action::SendToTag(8) },
    ],
    rules: &[],
    colors: Colors {
        fg_normal: 0xFFBBBBBB,
        bg_normal: 0xFF222222,
        fg_selected: 0xFFFFFFFF,
        bg_selected: 0xFF005577,
        bar_bg: 0xFF1A1A1A,
        border_focused: 0xFF005577,
        border_unfocused: 0xFF444444,
    },
};dToTag(8) },
        // Toggle floating
        KeyBinding { mods: MODKEY, key: Keysym::new(0x0073), action: Action::ToggleFloating },                // Mod+s
        // Fullscreen
        KeyBinding { mods: MODKEY, key: Keysym::new(0x0065), action: Action::ToggleFullscreen },              // Mod+e
    ],
    buttons: &[],
    rules: &[],
    colors: Colors {
        fg_normal: 0xFFBBBBBB,
        bg_normal: 0xFF222222,
        fg_selected: 0xFFFFFFFF,
        bg_selected: 0xFF005577,
        bar_bg: 0xFF222222,
        border_focused: 0xFF005577,
        border_unfocused: 0xFF444444,
    },
};

pub struct ButtonBinding {
    pub mods: ModMask,
    pub button: u8,
    pub action: Action,
}