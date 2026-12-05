//! User-facing defaults migrated from the supplied `st` configuration.
pub const APP_NAME: &str = "st-rust";
pub const TERM: &str = "st-rust-256color";
pub const DEFAULT_SHELL: &str = "/bin/sh";
pub const DEFAULT_COLS: usize = 80;
pub const DEFAULT_ROWS: usize = 24;
pub const BORDER_PX: usize = 10;
pub const FONT_SIZE: f32 = 14.0;
pub const MIN_FONT_SIZE: f32 = 8.0;
pub const MAX_FONT_SIZE: f32 = 32.0;
pub const FONT_SIZE_STEP: f32 = 1.0;
pub const CURSOR_BLINK_INTERVAL_MS: u64 = 500;
/// Minimum time between presented frames (~60 Hz). PTY-driven redraws are
/// coalesced to this interval so a chatty child cannot burn the CPU by
/// forcing one present per output batch.
pub const MIN_FRAME_INTERVAL_MS: u64 = 16;
pub const TAB_WIDTH: usize = 8;
pub const MAX_COLS: usize = 512;
pub const MAX_ROWS: usize = 256;
pub const MAX_SCROLLBACK: usize = 10_000;
pub const MAX_SCROLLBACK_CELLS: usize = 1_000_000;
pub const MAX_INPUT_CHUNK: usize = 16 * 1024;
pub const MAX_GRAPHEME_EXTENSIONS_PER_CELL: usize = 8;
pub const MAX_PASTE_BYTES: usize = 512 * 1024;
pub const MAX_OUTPUT_QUEUE_BYTES: usize = 1024 * 1024;
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;
pub const MAX_FONT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_TOTAL_FONT_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_FONT_FACES: usize = 8;
pub const MAX_FONT_PATH_CANDIDATES: usize = 96;
pub const MAX_FONT_DISCOVERY_ENTRIES: usize = 1_024;
pub const MAX_DISCOVERED_FONT_CANDIDATES: usize = 64;
pub const MAX_AUTO_NERD_FONT_FACES: usize = 3;
pub const MAX_COLOR_EMOJI_FONTS: usize = 5;
pub const MAX_COLOR_EMOJI_FONT_PATH_BYTES: usize = 4 * 1024;
pub const MIN_COLOR_EMOJI_UNITS_PER_EM: u16 = 16;
pub const MAX_COLOR_EMOJI_UNITS_PER_EM: u16 = 16_384;
pub const MAX_COLOR_EMOJI_FONT_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_TOTAL_COLOR_EMOJI_FONT_BYTES: u64 = 48 * 1024 * 1024;
pub const MAX_COLOR_GLYPH_CACHE_ENTRIES: usize = 256;
pub const MAX_COLOR_GLYPH_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_COLOR_GLYPH_DIMENSION: usize = 128;
pub const MAX_CJK_FONT_PATH_BYTES: usize = 4 * 1024;
pub const MAX_CJK_FONT_BYTES: u64 = 48 * 1024 * 1024;
pub const MIN_CJK_UNITS_PER_EM: u16 = 16;
pub const MAX_CJK_UNITS_PER_EM: u16 = 16_384;
pub const MAX_CJK_GLYPH_DIMENSION: usize = 128;
pub const MAX_CJK_GLYPH_CACHE_ENTRIES: usize = 256;
pub const MAX_CJK_GLYPH_MISS_ENTRIES: usize = 512;
pub const MAX_CJK_GLYPH_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_FONT_SEARCH_DEPTH: usize = 2;
pub const MAX_CSI_PARAMS: usize = 32;
pub const MAX_CSI_SUBPARAMS: usize = 8;
pub const MAX_OSC_BYTES: usize = 64 * 1024;
pub const MAX_OSC52_BYTES: usize = 48 * 1024 - 8;
pub const MAX_CLIPBOARD_REQUESTS: usize = 8;
pub const MAX_CSI_VALUE: u16 = 65_535;
pub const BACKGROUND: (u8, u8, u8) = (0x12, 0x13, 0x14);
pub const FOREGROUND: (u8, u8, u8) = (0xd7, 0xdc, 0xe1);
pub const CURSOR: (u8, u8, u8) = (0x6c, 0xb6, 0xff);

pub const ANSI_PALETTE: [(u8, u8, u8); 16] = [
    (0x4d, 0x54, 0x5c), (0xf8, 0x71, 0x71), (0x6e, 0xce, 0x8f), (0xe5, 0xc0, 0x7b),
    (0x6c, 0xb6, 0xff), (0xc7, 0x92, 0xea), (0x56, 0xd4, 0xdd), (0xcc, 0xd3, 0xda),
    (0x7e, 0x88, 0x93), (0xff, 0x9e, 0x91), (0x9a, 0xe6, 0xa7), (0xf7, 0xd6, 0x8a),
    (0x9e, 0xcb, 0xff), (0xdf, 0xab, 0xff), (0x8f, 0xe4, 0xec), (0xf5, 0xf7, 0xfa),
];

pub const PRIMARY_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/TTF/JetBrainsMonoNerdFontMono-Regular.ttf",
    "/usr/share/fonts/TTF/JetBrainsMonoNerdFont-Regular.ttf",
    "/usr/share/fonts/TTF/VictorMonoNerdFontMono-Regular.ttf",
    "/usr/share/fonts/TTF/VictorMonoNerdFont-Regular.ttf",
    "/usr/share/fonts/truetype/victor-mono/VictorMonoNerdFont-Regular.ttf",
    "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
];

pub const MONOSPACE_FALLBACK_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/TTF/FiraCodeNerdFontMono-Regular.ttf",
    "/usr/share/fonts/TTF/FiraCodeNerdFont-Regular.ttf",
    "/usr/share/fonts/TTF/MesloLGS NF Regular.ttf",
    "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/truetype/jetbrains-mono/JetBrainsMono-Regular.ttf",
    "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/usr/share/fonts/truetype/liberation2/LiberationMono-Regular.ttf",
];

pub const COLOR_EMOJI_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto/NotoColorEmoji.ttf",
    "/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf",
    "/usr/share/fonts/opentype/noto/NotoColorEmoji.ttf",
    "/usr/share/fonts/TTF/NotoColorEmoji.ttf",
    "/usr/local/share/fonts/NotoColorEmoji.ttf",
];

pub const CJK_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/TTF/NotoSansCJK-Regular.ttc",
    "/usr/local/share/fonts/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/wenquanyi/wqy-microhei/wqy-microhei.ttc",
    "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
    "/usr/local/share/fonts/wqy-microhei.ttc",
];

pub const SOURCE_HAN_CJK_FONT_CANDIDATES: [&[&str]; 5] = [
    &["/usr/share/fonts/adobe-source-han-sans/SourceHanSansJP-Regular.otf"],
    &["/usr/share/fonts/adobe-source-han-sans/SourceHanSansKR-Regular.otf"],
    &["/usr/share/fonts/adobe-source-han-sans/SourceHanSansCN-Regular.otf"],
    &["/usr/share/fonts/adobe-source-han-sans/SourceHanSansTW-Regular.otf"],
    &["/usr/share/fonts/adobe-source-han-sans/SourceHanSansHK-Regular.otf"],
];

pub const SYMBOL_FONT_CANDIDATES: &[&str] = &[
    "/usr/share/fonts/TTF/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
    "/usr/share/fonts/TTF/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
];

pub const FONT_SEARCH_DIRS: &[&str] = &[
    "/usr/share/fonts/nerd-fonts",
    "/usr/share/fonts/truetype/nerd-fonts",
    "/usr/share/fonts/TTF",
    "/usr/share/fonts/opentype",
    "/usr/share/fonts/truetype",
    "/usr/local/share/fonts",
];