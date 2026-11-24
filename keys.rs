use crate::layout::LayoutId;

#[derive(Debug, Clone, Copy)]
pub struct KeyBinding {
    pub mods: u16,
    pub key: u32,
    pub action: Action,
}

#[derive(Debug, Clone, Copy)]
pub enum Action {
    SetLayout(LayoutId),
    NextLayout,
    FocusNext,
    FocusPrev,
    IncMaster,
    DecMaster,
    ViewTag(usize),
    SendToTag(usize),
    ToggleFloating,
    ToggleFullscreen,
    KillClient,
    Quit,
}