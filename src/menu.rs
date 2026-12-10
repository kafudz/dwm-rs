//! Native, dynamic application menu in pure Rust.
//!
//! This is the dmenu replacement. It scans freedesktop `.desktop` files or
//! `PATH` executables on every launch, ranks them as the user types, and draws
//! the results with `x11rb` + `fontdue`. It uses no GTK, Cairo, C helper or
//! `unsafe` code; launching an app is a direct `Command::spawn`, not `sh -c`.

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Result};
#[cfg(target_os = "linux")]
use rustix::event::{poll, PollFd, PollFlags};
#[cfg(target_os = "linux")]
use rustix::io::Errno;
#[cfg(target_os = "linux")]
use rustix::process::{pidfd_open, Pid, PidfdFlags};
use x11rb::connection::Connection;
use x11rb::image::Image;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ButtonPressEvent, ChangeWindowAttributesAux, ClientMessageData,
    ClientMessageEvent, ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask,
    Gcontext, GrabMode, GrabStatus, InputFocus, PropMode, StackMode, Window, WindowClass,
    CLIENT_MESSAGE_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use crate::bar::write_pixels;
use crate::config::{DEFAULT_CONFIG, DEFAULT_TERMINAL};
use crate::font::FontSet;
use crate::keys::{KeyMap, MenuMode, CLEANMASK, CONTROL, LOCK, MOD4, SHIFT};
use crate::present;
use crate::util::Rect;

const MENU_WM_CLASS: &[u8] = b"dwm-rs-menu\0dwm-rs-menu\0";
const MENU_TITLE: &[u8] = b"dwm-rs menu";

const XK_BACKSPACE: u32 = 0xff08;
const XK_TAB: u32 = 0xff09;
const XK_RETURN: u32 = 0xff0d;
const XK_ESCAPE: u32 = 0xff1b;
const XK_HOME: u32 = 0xff50;
const XK_LEFT: u32 = 0xff51;
const XK_UP: u32 = 0xff52;
const XK_RIGHT: u32 = 0xff53;
const XK_DOWN: u32 = 0xff54;
const XK_PAGE_UP: u32 = 0xff55;
const XK_PAGE_DOWN: u32 = 0xff56;
const XK_END: u32 = 0xff57;
const XK_KP_ENTER: u32 = 0xff8d;
const XK_KP_0: u32 = 0xffb0;
const XK_KP_9: u32 = 0xffb9;
const XK_DELETE: u32 = 0xffff;

const ASCII_A: u32 = 0x0061;
const ASCII_E: u32 = 0x0065;
const ASCII_H: u32 = 0x0068;
const ASCII_K: u32 = 0x006b;
const ASCII_N: u32 = 0x006e;
const ASCII_P: u32 = 0x0070;
const ASCII_U: u32 = 0x0075;
const ASCII_W: u32 = 0x0077;

/// Space below the final visible row.
const LIST_PADDING: u32 = 4;
/// Blank space between application entries.
const ROW_GAP: u32 = 6;
/// Padding inside each application row, above and below the text.
const ROW_PADDING: u32 = 9;
/// Margin between the window edge and the input field / result rows.
const OUTER_PAD: u32 = 12;
/// Vertical padding inside the input field.
const FIELD_PAD_Y: u32 = 10;
/// Horizontal padding between a box's edge and its text.
const TEXT_INSET: u32 = 14;
/// Requested menu width in pixels. Narrow screens still clamp it down.
const MENU_WIDTH: u32 = 400;
/// Desktop entry files are normally small. Bound reads so a malformed or
/// unexpectedly large file cannot cause excessive allocation during launch.
const MAX_DESKTOP_ENTRY_BYTES: usize = 1024 * 1024;

/// Parsed command line for the menu child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuInvocation {
    pub mode: MenuMode,
    pub geometry: Option<Rect>,
    /// Optional absolute X coordinate for callers that explicitly want an
    /// anchored menu. The bar launcher leaves this unset so its popup is
    /// horizontally centred at the top of the selected monitor.
    pub anchor_center: Option<i32>,
}

/// Parse `--menu apps|commands [--geometry x,y,w,h]` and the short `--commands` form.
/// `None` means the arguments are not a menu invocation.
pub fn parse_cli(args: &[String]) -> Option<Result<MenuInvocation>> {
    match args.first().map(String::as_str) {
        Some("--menu" | "--commands") => Some(parse_menu_args(args)),
        _ => None,
    }
}

fn parse_menu_args(args: &[String]) -> Result<MenuInvocation> {
    let first = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| anyhow!("missing menu mode"))?;

    let (mode, rest) = if first == "--commands" {
        (MenuMode::Commands, &args[1..])
    } else {
        let value = args
            .get(1)
            .map(String::as_str)
            .ok_or_else(|| anyhow!("--menu needs apps or commands"))?;
        let mode = MenuMode::parse(value).ok_or_else(|| anyhow!("unknown menu mode: {value}"))?;
        (mode, &args[2..])
    };

    let mut geometry = None;
    let mut anchor_center = None;
    let mut i = 0;
    while i < rest.len() {
        let arg = &rest[i];
        if arg == "--geometry" {
            let value = rest
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| anyhow!("--geometry needs x,y,width,height"))?;
            geometry = Some(parse_rect(value)?);
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--geometry=") {
            geometry = Some(parse_rect(value)?);
            i += 1;
            continue;
        }
        if arg == "--anchor-center" {
            let value = rest
                .get(i + 1)
                .map(String::as_str)
                .ok_or_else(|| anyhow!("--anchor-center needs a pixel position"))?;
            anchor_center = Some(value.parse()?);
            i += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--anchor-center=") {
            anchor_center = Some(value.parse()?);
            i += 1;
            continue;
        }
        return Err(anyhow!("unknown menu argument: {arg}"));
    }
    Ok(MenuInvocation {
        mode,
        geometry,
        anchor_center,
    })
}

pub(crate) fn parse_rect(value: &str) -> Result<Rect> {
    let parts: Vec<&str> = value.split(',').map(str::trim).collect();
    let parse = |index: usize, label: &str| -> Result<String> {
        parts
            .get(index)
            .map(|part| (*part).to_owned())
            .ok_or_else(|| anyhow!("missing {label} in menu geometry"))
    };
    if parts.len() != 4 {
        return Err(anyhow!("menu geometry must be x,y,width,height"));
    }
    Ok(Rect::new(
        parse(0, "x")?.parse()?,
        parse(1, "y")?.parse()?,
        parse(2, "width")?.parse()?,
        parse(3, "height")?.parse()?,
    ))
}

/// One launchable entry. `argv` is already split and field codes are removed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopApp {
    pub name: String,
    pub exec: String,
    pub argv: Vec<String>,
    pub search: String,
    pub terminal: bool,
    /// Launch working directory (`WorkingDirectory=`), absolute once loaded.
    pub workdir: Option<PathBuf>,
    /// Pre-lowercased characters for zero-allocation fuzzy searching.
    pub name_lower: Vec<char>,
    /// Pre-lowercased characters for zero-allocation fuzzy searching.
    pub search_lower: Vec<char>,
}

fn terminal_argv(command: &[String]) -> Vec<String> {
    let mut args = vec![DEFAULT_TERMINAL.to_owned(), "-e".to_owned()];
    args.extend(command.iter().cloned());
    args
}

impl DesktopApp {
    fn new(name: String, exec: String, search: String, terminal: bool) -> Self {
        let argv = split_exec(&exec);
        let name_lower = name.chars().flat_map(char::to_lowercase).collect();
        let search_lower = search.chars().flat_map(char::to_lowercase).collect();
        Self {
            name,
            exec,
            argv,
            search,
            terminal,
            workdir: None,
            name_lower,
            search_lower,
        }
    }

    fn launch(&self) {
        if self.argv.is_empty() {
            return;
        }
        let mut argv = if self.terminal {
            terminal_argv(&self.argv)
        } else {
            self.argv.clone()
        };
        let Some(program) = argv.first().cloned() else {
            return;
        };
        argv.remove(0);
        let mut command = Command::new(program);
        command.args(argv);
        if let Some(dir) = &self.workdir {
            if dir.is_dir() {
                command.current_dir(dir);
            }
        }
        // Keep the handle and wait for it: a dropped `Child` is never reaped
        // and stays `<defunct>` for as long as this process lives.
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => crate::network::reap_in_background(child),
            Err(error) => eprintln!("dwm-rs: could not launch {:?}: {error}", self.name),
        }
    }
}

/// Parse the `[Desktop Entry]` group of a freedesktop `.desktop` file.
pub(crate) fn parse_desktop_entry(content: &str) -> Option<DesktopApp> {
    let mut in_entry = false;
    let mut kind = None;
    let mut name = None;
    let mut localized_names = Vec::new();
    let mut generic = None;
    let mut keywords = None;
    let mut comment = None;
    let mut exec = None;
    let mut try_exec = None;
    let mut hidden = false;
    let mut terminal = false;
    let mut workdir: Option<String> = None;
    let mut only_show_in: Vec<String> = Vec::new();
    let mut not_show_in: Vec<String> = Vec::new();

    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Type" => kind = Some(value.to_owned()),
            "Name" => name = Some(value.to_owned()),
            k if k.starts_with("Name[") && k.ends_with(']') => {
                localized_names.push((k[5..k.len() - 1].to_owned(), value.to_owned()));
            }
            "GenericName" => generic = Some(value.to_owned()),
            "Keywords" => keywords = Some(value.to_owned()),
            "Comment" => comment = Some(value.to_owned()),
            "Exec" => exec = Some(value.to_owned()),
            "TryExec" => try_exec = Some(value.to_owned()),
            "Hidden" | "NoDisplay" => hidden |= is_true(value),
            "Terminal" => terminal = is_true(value),
            "WorkingDirectory" => workdir = Some(value.to_owned()),
            "OnlyShowIn" => only_show_in = split_list(value),
            "NotShowIn" => not_show_in = split_list(value),
            _ => {}
        }
    }

    if kind.as_deref().is_some_and(|kind| kind != "Application") || hidden {
        return None;
    }
    if let Some(try_exec) = try_exec {
        if !try_exec.is_empty() && !executable_exists(&try_exec) {
            return None;
        }
    }
    if !only_show_in.is_empty() {
        let current = desktop_names();
        if !current.is_empty()
            && !only_show_in
                .iter()
                .any(|v| current.iter().any(|c| eq_ignore(v, c)))
        {
            return None;
        }
    }
    if !not_show_in.is_empty() {
        let current = desktop_names();
        if not_show_in
            .iter()
            .any(|v| current.iter().any(|c| eq_ignore(v, c)))
        {
            return None;
        }
    }

    let mut name = name?;
    for locale in locale_candidates() {
        if let Some((_, localized)) = localized_names
            .iter()
            .find(|(key, _)| eq_ignore(key, &locale))
        {
            name = localized.clone();
            break;
        }
    }

    let raw_exec = expand_exec(&exec?);
    if name.is_empty() || raw_exec.is_empty() || split_exec(&raw_exec).is_empty() {
        return None;
    }

    let search = [name.as_str(), generic.as_deref().unwrap_or(""), &raw_exec]
        .iter()
        .copied()
        .chain(keywords.as_deref())
        .chain(comment.as_deref())
        .collect::<Vec<_>>()
        .join(" ");

    let mut app = DesktopApp::new(name, raw_exec, search, terminal);
    app.workdir = workdir.filter(|v| !v.is_empty()).map(PathBuf::from);
    Some(app)
}

fn is_true(value: &str) -> bool {
    eq_ignore(value, "true")
}

fn eq_ignore(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

fn desktop_names() -> Vec<String> {
    env::var("XDG_CURRENT_DESKTOP")
        .map(|value| split_list(&value))
        .unwrap_or_default()
}

fn locale_candidates() -> Vec<String> {
    let raw = env::var("LC_MESSAGES")
        .or_else(|_| env::var("LANG"))
        .unwrap_or_default();
    let locale = raw.split('.').next().unwrap_or("").replace('-', "");
    let mut out = Vec::new();
    if !locale.is_empty() {
        out.push(locale.clone());
        if let Some((language, _)) = locale.split_once('_') {
            out.push(language.to_owned());
        }
    }
    out
}

/// Remove freedesktop field codes. The menu launches apps without file or URL
/// arguments, so `%f`, `%U`, etc. all disappear; `%%` becomes a literal `%`.
pub(crate) fn expand_exec(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars();
    let mut skip_space = false;
    while let Some(c) = chars.next() {
        if skip_space && c.is_whitespace() {
            skip_space = false;
            continue;
        }
        skip_space = false;
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('%') => out.push('%'),
            Some('f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {
                skip_space = true;
            }
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out.trim().to_owned()
}

/// Split an Exec value into argv without invoking a shell. Per the desktop
/// entry specification only double quotes group arguments (single quotes
/// are ordinary characters, so `Don't` stays intact); a backslash escapes
/// the next character literally.
pub(crate) fn split_exec(command: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut escaped = false;
    let mut started = false;

    for c in command.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            started = true;
            continue;
        }
        if c == '\\' {
            escaped = true;
            started = true;
            continue;
        }
        if c == '"' {
            quoted = !quoted;
            started = true;
            continue;
        }
        if c.is_whitespace() && !quoted {
            if started {
                args.push(std::mem::take(&mut current));
                started = false;
            }
            continue;
        }
        current.push(c);
        started = true;
    }
    if started {
        args.push(current);
    }
    args
}

/// Subsequence score with bonuses for prefix, word-start and adjacent matches.
/// `None` means the query does not match.
///
/// **Performance:** Takes pre-lowercased `&[char]` slices to guarantee zero
/// allocations during the hot path (keystroke evaluation).
pub(crate) fn fuzzy_score(haystack: &[char], needle: &[char]) -> Option<u32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 0u32;
    let mut next = 0usize;
    let mut previous_match = false;

    for (i, &c) in haystack.iter().enumerate() {
        if c != needle[next] {
            previous_match = false;
            continue;
        }
        score += 10;
        if i == 0 {
            score += 20;
        }
        if previous_match {
            score += 15;
        }
        if i > 0 && !haystack[i - 1].is_alphanumeric() {
            score += 12;
        }
        previous_match = true;
        next += 1;
        if next == needle.len() {
            return Some(score);
        }
    }
    None
}

fn executable_exists(name: &str) -> bool {
    if name.contains('/') {
        is_executable(Path::new(name))
    } else {
        find_in_path(name).is_some()
    }
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    for dir in env::split_paths(&path) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

fn unique_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    dirs.into_iter()
        .filter(|dir| seen.insert(dir.clone()))
        .collect()
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    match env::var_os("XDG_DATA_HOME") {
        Some(home) => dirs.push(PathBuf::from(home).join("applications")),
        None => {
            if let Some(home) = env::var_os("HOME") {
                dirs.push(PathBuf::from(home).join(".local/share/applications"));
            }
        }
    }
    match env::var_os("XDG_DATA_DIRS") {
        Some(value) => {
            for dir in env::split_paths(&value) {
                dirs.push(dir.join("applications"));
            }
        }
        None => {
            dirs.push(PathBuf::from("/usr/local/share/applications"));
            dirs.push(PathBuf::from("/usr/share/applications"));
        }
    }
    unique_dirs(dirs)
}

/// Load desktop applications from every XDG data directory.
pub fn load_desktop_apps() -> Vec<DesktopApp> {
    load_apps_from_dirs(&application_dirs())
}

/// Load from explicit roots (user dir first, so it shadows by desktop ID).
/// Directories are walked recursively; an entry's desktop ID is its
/// relative path with `/` replaced by `-`, so `sub/foo.desktop` does not
/// shadow a top-level `foo.desktop`. Display-name collisions are kept:
/// distinct applications may share a name.
fn load_apps_from_dirs(dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = HashSet::new();
    let mut apps = Vec::new();
    for dir in dirs {
        collect_desktop_files(dir, dir, &mut seen_ids, &mut apps);
    }
    apps
}

fn collect_desktop_files(
    base: &Path,
    dir: &Path,
    seen_ids: &mut HashSet<String>,
    apps: &mut Vec<DesktopApp>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|ty| ty.is_dir()) {
            collect_desktop_files(base, &path, seen_ids, apps);
            continue;
        }
        if path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        let Ok(rel) = path.strip_prefix(base) else {
            continue;
        };
        // Insert before parsing so a Hidden=true entry in a higher-priority
        // directory shadows the same ID below it, per the specification.
        if !seen_ids.insert(rel.to_string_lossy().replace('/', "-")) {
            continue;
        }
        let Ok(file) = fs::File::open(&path) else {
            continue;
        };
        let mut content = String::new();
        if file
            .take((MAX_DESKTOP_ENTRY_BYTES + 1) as u64)
            .read_to_string(&mut content)
            .is_err()
            || content.len() > MAX_DESKTOP_ENTRY_BYTES
        {
            continue;
        }
        let Some(mut app) = parse_desktop_entry(&content) else {
            continue;
        };
        if let Some(wd) = &app.workdir {
            if !wd.is_absolute() {
                app.workdir = path.parent().map(|parent| parent.join(wd));
            }
        }
        apps.push(app);
    }
}

/// Load PATH executables for the classic dmenu_run replacement mode.
pub fn load_path_commands() -> Vec<DesktopApp> {
    let Some(path) = env::var_os("PATH") else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut apps = Vec::new();

    for dir in env::split_paths(&path) {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !is_executable(&path) {
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.starts_with('.') || !seen.insert(name.to_owned()) {
                continue;
            }
            apps.push(DesktopApp::new(
                name.to_owned(),
                name.to_owned(),
                name.to_owned(),
                false,
            ));
        }
    }
    apps
}

fn ranked_indices(apps: &[DesktopApp], query: &[char]) -> Vec<usize> {
    let mut scored: Vec<(u32, usize)> = apps
        .iter()
        .enumerate()
        .filter_map(|(i, app)| {
            let score = fuzzy_score(&app.name_lower, query)
                .map(|score| score.saturating_add(1000))
                .or_else(|| fuzzy_score(&app.search_lower, query))?;
            Some((score, i))
        })
        .collect();

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            // Zero-allocation tie-breaker using pre-computed lowercase chars
            .then_with(|| apps[a.1].name_lower.cmp(&apps[b.1].name_lower))
            .then_with(|| apps[a.1].name.cmp(&apps[b.1].name))
    });
    scored.into_iter().map(|(_, i)| i).collect()
}

struct MenuState {
    query: String,
    query_lower: Vec<char>,
    cursor: usize,
    ranked: Vec<usize>,
    selected: usize,
    scroll: usize,
}

impl MenuState {
    fn new(apps: &[DesktopApp]) -> Self {
        let ranked = ranked_indices(apps, &[]);
        Self {
            query: String::new(),
            query_lower: Vec::new(),
            cursor: 0,
            ranked,
            selected: 0,
            scroll: 0,
        }
    }

    fn refresh(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        self.cursor = self.cursor.min(self.query.chars().count());
        self.ranked = ranked_indices(apps, &self.query_lower);
        self.selected = self.selected.min(self.ranked.len().saturating_sub(1));
        self.clamp_scroll(visible_rows);
    }

    fn replace_query(&mut self, chars: Vec<char>, apps: &[DesktopApp], visible_rows: usize) {
        self.cursor = self.cursor.min(chars.len());
        self.query = chars.into_iter().collect();
        // Trim whitespace for the search needle, matching upstream behavior.
        self.query_lower = self
            .query
            .trim()
            .chars()
            .flat_map(char::to_lowercase)
            .collect();
        self.refresh(apps, visible_rows);
    }

    fn prefix(&self) -> String {
        self.query.chars().take(self.cursor).collect()
    }

    fn move_cursor(&mut self, delta: i32) {
        let len = self.query.chars().count() as i32;
        self.cursor = (self.cursor as i32).saturating_add(delta).clamp(0, len) as usize;
    }

    fn insert(&mut self, c: char, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.insert(self.cursor.min(chars.len()), c);
        self.cursor += 1;
        self.replace_query(chars, apps, visible_rows);
    }

    fn backspace(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        if self.cursor == 0 {
            return;
        }
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.remove(self.cursor - 1);
        self.cursor -= 1;
        self.replace_query(chars, apps, visible_rows);
    }

    fn delete(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let chars: Vec<char> = self.query.chars().collect();
        if self.cursor >= chars.len() {
            return;
        }
        let mut chars = chars;
        chars.remove(self.cursor);
        self.replace_query(chars, apps, visible_rows);
    }

    fn clear_before(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.drain(..self.cursor.min(chars.len()));
        self.cursor = 0;
        self.replace_query(chars, apps, visible_rows);
    }

    fn clear_after(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        chars.truncate(self.cursor.min(chars.len()));
        self.replace_query(chars, apps, visible_rows);
    }

    fn delete_word_before(&mut self, apps: &[DesktopApp], visible_rows: usize) {
        let mut chars: Vec<char> = self.query.chars().collect();
        let mut start = self.cursor.min(chars.len());
        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        chars.drain(start..self.cursor.min(chars.len()));
        self.cursor = start;
        self.replace_query(chars, apps, visible_rows);
    }

    fn clamp_scroll(&mut self, visible_rows: usize) {
        let visible = visible_rows.max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        if self.selected >= self.scroll + visible {
            self.scroll = self.selected + 1 - visible;
        }
    }

    fn move_selection(&mut self, delta: i32, visible_rows: usize) {
        if self.ranked.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            return;
        }
        let len = self.ranked.len() as i32;
        self.selected = (self.selected as i32 + delta).clamp(0, len - 1) as usize;
        self.clamp_scroll(visible_rows);
    }

    fn jump(&mut self, index: usize, visible_rows: usize) {
        if self.ranked.is_empty() {
            return;
        }
        self.selected = index.min(self.ranked.len() - 1);
        self.clamp_scroll(visible_rows);
    }
}

pub(crate) fn keysym_to_char(sym: u32) -> Option<char> {
    if sym & 0xff00_0000 == 0x0100_0000 {
        return char::from_u32(sym & 0x00ff_ffff);
    }
    if (XK_KP_0..=XK_KP_9).contains(&sym) {
        return char::from_digit(sym - XK_KP_0, 10);
    }
    if sym < 0x100 {
        return char::from_u32(sym);
    }
    None
}

pub(crate) fn keymap(conn: &RustConnection) -> Result<KeyMap> {
    let setup = conn.setup();
    let reply = conn
        .get_keyboard_mapping(setup.min_keycode, setup.max_keycode - setup.min_keycode + 1)?
        .reply()?;
    Ok(KeyMap::new(
        setup.min_keycode,
        reply.keysyms_per_keycode,
        reply.keysyms,
    ))
}

fn menu_rect(
    area: Rect,
    screen_width: u32,
    screen_height: u32,
    anchor_center: Option<i32>,
) -> (i16, i16, u16, u16) {
    let margin_y = 80u32.min(area.h / 2);
    let limit = u32::from(u16::MAX);
    let width = MENU_WIDTH.min(area.w).min(screen_width).clamp(1, limit);
    let height = area.h.saturating_sub(margin_y * 2).clamp(1, 560.min(limit));
    let x = anchor_center
        .map(|centre| centre.saturating_sub((width / 2) as i32))
        .unwrap_or_else(|| area.x.saturating_add(((area.w - width) / 2) as i32));
    let y = area.y.saturating_add(margin_y as i32);
    let max_x = screen_width.saturating_sub(width) as i32;
    let max_y = screen_height.saturating_sub(height) as i32;
    (
        x.clamp(0, max_x).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y.clamp(0, max_y).clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        width as u16,
        height as u16,
    )
}

fn desired_height(result_count: usize, input_h: u32, row_h: u32, max_height: u32) -> u32 {
    let list_top = input_h.saturating_add(LIST_PADDING);
    let rows = result_count.max(1) as u32;
    let needed = list_top.saturating_add(rows.saturating_mul(row_h));
    let minimum = list_top.saturating_add(row_h);
    needed.clamp(minimum.min(max_height), max_height)
}

pub(crate) fn mix(base: u32, over: u32, t: f32) -> u32 {
    let channel = |shift: u32| {
        let a = ((base >> shift) & 0xff) as f32;
        let b = ((over >> shift) & 0xff) as f32;
        (a + (b - a) * t).round().clamp(0.0, 255.0) as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

fn field_height(font: &FontSet) -> u32 {
    font.height + FIELD_PAD_Y * 2
}

pub(crate) fn round_corners(
    pixels: &mut [u32],
    img_w: u32,
    img_h: u32,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    under: u32,
) {
    if w < 6 || h < 6 {
        return;
    }
    let (right, bottom) = (x + w as i32 - 1, y + h as i32 - 1);
    let cuts = [(0, 0), (1, 0), (0, 1)];
    for (dx, dy) in cuts {
        for (px, py) in [
            (x + dx, y + dy),
            (right - dx, y + dy),
            (x + dx, bottom - dy),
            (right - dx, bottom - dy),
        ] {
            FontSet::fill_rect(pixels, img_w, img_h, px, py, 1, 1, under);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    image: &mut Option<Image<'static>>,
    pixels: &mut Vec<u32>,
    state: &MenuState,
    apps: &[DesktopApp],
    prompt: &str,
    font: &FontSet,
    width: u32,
    height: u32,
    root_depth: u8,
    input_h: u32,
    row_h: u32,
) -> Result<()> {
    let colors = DEFAULT_CONFIG.colors;
    let bg = colors.norm_bg & 0x00ff_ffff;
    let dim = mix(bg, colors.norm_fg, 0.55);
    let field_bg = mix(bg, colors.norm_fg, 0.09);
    let accent = colors.sel_bg & 0x00ff_ffff;
    let border = mix(colors.norm_border, accent, 0.6);

    pixels.clear();
    pixels.resize(width as usize * height as usize, bg);

    FontSet::fill_rect(pixels, width, height, 0, 0, width, 1, border);
    FontSet::fill_rect(
        pixels,
        width,
        height,
        0,
        height as i32 - 1,
        width,
        1,
        border,
    );
    FontSet::fill_rect(pixels, width, height, 0, 0, 1, height, border);
    FontSet::fill_rect(
        pixels,
        width,
        height,
        width as i32 - 1,
        0,
        1,
        height,
        border,
    );

    let pad = OUTER_PAD as i32;
    let field_w = width.saturating_sub(OUTER_PAD * 2);
    let field_h = field_height(font);
    FontSet::fill_rect(pixels, width, height, pad, pad, field_w, field_h, field_bg);
    FontSet::fill_rect(pixels, width, height, pad, pad, 3, field_h, accent);
    round_corners(pixels, width, height, pad, pad, field_w, field_h, bg);

    let text_y = pad + FIELD_PAD_Y as i32;
    let prompt_x = pad + TEXT_INSET as i32;
    let prompt_width = font.text_width(prompt);
    font.draw_text_at(
        pixels, width, height, prompt_x, text_y, field_w, 0, prompt, dim,
    );

    let count = state.ranked.len().to_string();
    let count_width = font.text_width(&count);
    let count_x = pad + field_w as i32 - TEXT_INSET as i32 - count_width as i32;
    font.draw_text_at(
        pixels,
        width,
        height,
        count_x,
        text_y,
        count_width + 2,
        0,
        &count,
        dim,
    );

    let query_x = prompt_x + prompt_width as i32 + 4;
    let query_width = (count_x - 12 - query_x).max(0) as u32;
    font.draw_text_at(
        pixels,
        width,
        height,
        query_x,
        text_y,
        query_width,
        0,
        &state.query,
        colors.sel_fg,
    );

    let caret_x = query_x + font.text_width(&state.prefix()) as i32;
    if caret_x < count_x - 8 {
        FontSet::fill_rect(
            pixels,
            width,
            height,
            caret_x,
            text_y,
            2,
            font.height,
            colors.sel_fg,
        );
    }

    let visible_rows = (height.saturating_sub(input_h + LIST_PADDING) / row_h) as usize;
    let item_h = row_h.saturating_sub(ROW_GAP);
    let item_w = width.saturating_sub(OUTER_PAD * 2);
    let text_dy = (item_h.saturating_sub(font.height) / 2) as i32;
    let row_text_x = pad + TEXT_INSET as i32;
    let row_text_w = item_w.saturating_sub(TEXT_INSET * 2);

    if state.ranked.is_empty() {
        font.draw_text_at(
            pixels,
            width,
            height,
            row_text_x,
            input_h as i32 + text_dy,
            row_text_w,
            0,
            "No matching entries",
            dim,
        );
    }

    for (row, &idx) in state
        .ranked
        .iter()
        .skip(state.scroll)
        .take(visible_rows)
        .enumerate()
    {
        let y = input_h as i32 + row as i32 * row_h as i32;
        let selected = state.scroll + row == state.selected;
        let fg = if selected {
            colors.sel_fg
        } else {
            colors.norm_fg
        };
        if selected {
            FontSet::fill_rect(pixels, width, height, pad, y, item_w, item_h, accent);
            round_corners(pixels, width, height, pad, y, item_w, item_h, bg);
        }
        font.draw_text_at(
            pixels,
            width,
            height,
            row_text_x,
            y + text_dy,
            row_text_w,
            0,
            &apps[idx].name,
            fg,
        );
    }

    let total = state.ranked.len();
    if visible_rows > 0 && total > visible_rows {
        let track_h = (visible_rows as u32 * row_h).saturating_sub(ROW_GAP);
        let thumb_h =
            (track_h * visible_rows as u32 / total as u32).clamp(20.min(track_h), track_h);
        let travel = track_h - thumb_h;
        let max_scroll = (total - visible_rows).max(1) as u32;
        let thumb_y = input_h as i32 + (travel * state.scroll as u32 / max_scroll) as i32;
        FontSet::fill_rect(
            pixels,
            width,
            height,
            width as i32 - 6,
            thumb_y,
            3,
            thumb_h,
            mix(bg, colors.norm_fg, 0.35),
        );
    }

    let needs_buffer = image
        .as_ref()
        .is_none_or(|img| img.width() != width as u16 || img.height() != height as u16);
    if needs_buffer {
        *image = Some(Image::allocate_native(
            width as u16,
            height as u16,
            root_depth,
            conn.setup(),
        )?);
    }
    let Some(image) = image.as_mut() else {
        return Err(anyhow!("image buffer is unavailable"));
    };
    write_pixels(image, pixels.as_slice());
    present::put_image(conn, window, gc, root_depth, image)?;
    Ok(())
}

fn menu_loop(
    conn: &RustConnection,
    gc: Gcontext,
    window: Window,
    apps: &[DesktopApp],
    prompt: &str,
    font: &FontSet,
    map: &KeyMap,
    width: u32,
    height: u32,
    root_depth: u8,
    input_h: u32,
    row_h: u32,
    max_height: u32,
) -> Result<()> {
    let mut state = MenuState::new(apps);
    let mut pixels = Vec::new();
    let mut image = None;
    let mut current_height = height;

    loop {
        let next_height = desired_height(state.ranked.len(), input_h, row_h, max_height);
        if next_height != current_height {
            conn.configure_window(window, &ConfigureWindowAux::new().height(next_height))?;
            current_height = next_height;
        }

        // CRITICAL FIX: Calculate visible_rows dynamically based on current_height,
        // not max_height. Otherwise, scrolling and page-down go out of bounds when
        // the menu window shrinks.
        let visible_rows =
            (current_height.saturating_sub(input_h.saturating_add(LIST_PADDING)) / row_h) as usize;

        draw(
            conn,
            gc,
            window,
            &mut image,
            &mut pixels,
            &state,
            apps,
            prompt,
            font,
            width,
            current_height,
            root_depth,
            input_h,
            row_h,
        )?;
        conn.flush()?;

        match conn.wait_for_event()? {
            Event::KeyPress(e) => {
                let key_state = u16::from(e.state);
                let clean = key_state & CLEANMASK;
                let caps_letter = key_state & LOCK != 0
                    && map
                        .lookup(e.detail, 0)
                        .and_then(char::from_u32)
                        .is_some_and(char::is_alphabetic);
                let level = if key_state & SHIFT != 0 || caps_letter {
                    1
                } else {
                    0
                };
                let sym = map
                    .lookup(e.detail, level)
                    .or_else(|| map.lookup(e.detail, 0))
                    .unwrap_or(0);

                if clean & CONTROL != 0 {
                    let handled = match sym {
                        ASCII_U | 0x0055 => {
                            state.clear_before(apps, visible_rows);
                            true
                        }
                        ASCII_H | 0x0048 => {
                            state.backspace(apps, visible_rows);
                            true
                        }
                        ASCII_W | 0x0057 => {
                            state.delete_word_before(apps, visible_rows);
                            true
                        }
                        ASCII_K | 0x004b => {
                            state.clear_after(apps, visible_rows);
                            true
                        }
                        ASCII_A | 0x0041 => {
                            state.move_cursor(i32::MIN);
                            true
                        }
                        ASCII_E | 0x0045 => {
                            state.move_cursor(i32::MAX);
                            true
                        }
                        ASCII_N | 0x004e => {
                            state.move_selection(1, visible_rows);
                            true
                        }
                        ASCII_P | 0x0050 => {
                            state.move_selection(-1, visible_rows);
                            true
                        }
                        XK_HOME => {
                            state.jump(0, visible_rows);
                            true
                        }
                        XK_END => {
                            state.jump(state.ranked.len().saturating_sub(1), visible_rows);
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        continue;
                    }
                }

                match sym {
                    XK_ESCAPE => break,
                    XK_RETURN | XK_KP_ENTER => {
                        if let Some(&idx) = state.ranked.get(state.selected) {
                            apps[idx].launch();
                        }
                        break;
                    }
                    XK_BACKSPACE => state.backspace(apps, visible_rows),
                    XK_DELETE => state.delete(apps, visible_rows),
                    XK_LEFT => state.move_cursor(-1),
                    XK_RIGHT => state.move_cursor(1),
                    XK_HOME => state.move_cursor(i32::MIN),
                    XK_END => state.move_cursor(i32::MAX),
                    XK_UP => state.move_selection(-1, visible_rows),
                    XK_DOWN => state.move_selection(1, visible_rows),
                    XK_PAGE_UP => state.move_selection(-(visible_rows as i32), visible_rows),
                    XK_PAGE_DOWN => state.move_selection(visible_rows as i32, visible_rows),
                    XK_TAB => {
                        state.move_selection(if clean & SHIFT != 0 { -1 } else { 1 }, visible_rows)
                    }
                    _ => {
                        if clean & (CONTROL | MOD4) == 0 {
                            if let Some(c) = keysym_to_char(sym) {
                                state.insert(c, apps, visible_rows);
                            }
                        }
                    }
                }
            }
            Event::MotionNotify(e) => {
                // Hover follows the pointer, mirroring the click row mapping
                // below so the highlighted row is the one a click launches.
                if e.event == window && i32::from(e.event_y) >= input_h as i32 {
                    let offset = (i32::from(e.event_y) - input_h as i32) as u32;
                    let in_columns = i32::from(e.event_x) >= OUTER_PAD as i32
                        && i32::from(e.event_x) < width as i32 - OUTER_PAD as i32;
                    let inside_row = in_columns && offset % row_h < row_h.saturating_sub(ROW_GAP);
                    if inside_row {
                        let row = state.scroll + (offset / row_h) as usize;
                        if row < state.ranked.len() && row != state.selected {
                            state.selected = row;
                            state.clamp_scroll(visible_rows);
                        }
                    }
                }
            }
            Event::ButtonPress(e) => {
                let inside = e.event == window
                    && e.event_x >= 0
                    && e.event_y >= 0
                    && i32::from(e.event_x) < width as i32
                    && i32::from(e.event_y) < current_height as i32;
                if !inside {
                    relay_click_to_wm(conn, window, &e);
                    break;
                }

                match e.detail {
                    1 => {
                        let y = i32::from(e.event_y);
                        if y >= input_h as i32 {
                            let offset = (y - input_h as i32) as u32;
                            let row = state.scroll + offset as usize / row_h as usize;
                            let in_columns = i32::from(e.event_x) >= OUTER_PAD as i32
                                && i32::from(e.event_x) < width as i32 - OUTER_PAD as i32;
                            let inside_row =
                                in_columns && offset % row_h < row_h.saturating_sub(ROW_GAP);
                            if inside_row && row < state.ranked.len() {
                                state.selected = row;
                                apps[state.ranked[row]].launch();
                                break;
                            }
                        }
                    }
                    4 => state.move_selection(-1, visible_rows),
                    5 => state.move_selection(1, visible_rows),
                    _ => {}
                }
            }
            Event::UnmapNotify(e) if e.window == window => break,
            Event::DestroyNotify(e) if e.window == window => break,
            _ => {}
        }
    }
    Ok(())
}

/// Hand a dismissing outside click to the WM before closing, so it can
/// retarget the click in the same gesture: a click on a bar item closes
/// this popup and opens that item's popup (overline included); other
/// clicks are simply consumed by the closed popup, as before. (Replaying
/// the press with `AllowEvents` does not work here: this grab was taken
/// by request, not activated by the press, so there is nothing to replay.)
pub(crate) fn relay_click_to_wm(conn: &RustConnection, window: Window, press: &ButtonPressEvent) {
    // ClientMessages are delivered to the client that created the target
    // window, so address the WM's supporting-wm-check window (published
    // on the root) rather than the root itself.
    let Some(root) = conn
        .query_tree(window)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|tree| tree.parent)
    else {
        return;
    };
    let Some(check_atom) = conn
        .intern_atom(false, b"_NET_SUPPORTING_WM_CHECK")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
    else {
        return;
    };
    let Some(target) = conn
        .get_property(false, root, check_atom, AtomEnum::WINDOW, 0, 1)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().and_then(|mut it| it.next()))
    else {
        return;
    };
    let Some(atom) = conn
        .intern_atom(false, b"_DWM_RS_POPUP_CLICK")
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .map(|reply| reply.atom)
    else {
        return;
    };
    let _ = conn.send_event(
        false,
        target,
        EventMask::NO_EVENT,
        ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: target,
            type_: atom,
            data: ClientMessageData::from([
                press.root_x as i32 as u32,
                press.root_y as i32 as u32,
                u32::from(press.detail),
                u32::from(press.state),
                press.time,
            ]),
        },
    );
    let _ = conn.flush();
}

pub(crate) fn grab_keyboard(conn: &RustConnection, window: Window) -> bool {
    for _ in 0..40 {
        let status = conn
            .grab_keyboard(
                false,
                window,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.status);
        if status == Some(GrabStatus::SUCCESS) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

/// Own both input grabs for the lifetime of a popup.
///
/// A popup that failed to acquire either grab used to enter its blocking event
/// loop anyway. In that state Escape could be ignored and clicks outside the
/// window were never delivered to it, leaving an apparently frozen popup on
/// screen. Acquiring the grabs is now an all-or-nothing operation. The pointer
/// grab uses `owner_events = false`, so outside clicks are always delivered to
/// the popup window with coordinates relative to that window.
pub(crate) struct PopupSession<'a> {
    conn: &'a RustConnection,
    previous_revert_to: InputFocus,
    previous_focus: Window,
}

impl<'a> PopupSession<'a> {
    pub(crate) fn acquire(
        conn: &'a RustConnection,
        window: Window,
        pointer_events: EventMask,
    ) -> Result<Self> {
        let previous = conn.get_input_focus()?.reply()?;

        if !grab_keyboard(conn, window) {
            return Err(anyhow!("could not acquire the X11 keyboard grab for popup"));
        }

        let mut pointer_grabbed = false;
        for _ in 0..40 {
            let status = conn
                .grab_pointer(
                    false,
                    window,
                    pointer_events,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    x11rb::NONE,
                    x11rb::CURRENT_TIME,
                )
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|reply| reply.status);
            if status == Some(GrabStatus::SUCCESS) {
                pointer_grabbed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        if !pointer_grabbed {
            conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
            conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                .ok();
            conn.flush().ok();
            return Err(anyhow!("could not acquire the X11 pointer grab for popup"));
        }

        let focus_cookie =
            match conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME) {
                Ok(cookie) => cookie,
                Err(error) => {
                    conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
                    conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
                    conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                        .ok();
                    conn.flush().ok();
                    return Err(error.into());
                }
            };
        if let Err(error) = focus_cookie.check() {
            conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
            conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
            conn.set_input_focus(previous.revert_to, previous.focus, x11rb::CURRENT_TIME)
                .ok();
            conn.flush().ok();
            return Err(error.into());
        }

        let session = Self {
            conn,
            previous_revert_to: previous.revert_to,
            previous_focus: previous.focus,
        };
        // If flushing fails, `session` is dropped and releases both grabs.
        conn.flush()?;
        Ok(session)
    }
}

/// Make a popup process exit when the window manager that started it is gone
/// (crash, kill, replaced by another WM). Without this a popup could outlive
/// dwm-rs and sit on the screen of the next session.
pub(crate) fn exit_when_orphaned() {
    let parent = std::os::unix::process::parent_id();
    let result = std::thread::Builder::new()
        .name("dwm-rs-popup-parent-watch".into())
        .stack_size(128 * 1024)
        .spawn(move || watch_parent_exit(parent));
    if let Err(error) = result {
        tracing::error!(%error, "could not start popup parent watcher; closing popup safely");
        std::process::exit(1);
    }
}

/// Sleep in the kernel until the window-manager parent exits. Linux pidfds
/// avoid the old 500 ms timer wake-up while a popup is open. Older kernels or
/// restricted environments retain a low-frequency parent-ID fallback.
#[cfg(target_os = "linux")]
fn watch_parent_exit(parent: u32) {
    if std::os::unix::process::parent_id() != parent {
        std::process::exit(0);
    }

    let parent_pid = i32::try_from(parent).ok().and_then(Pid::from_raw);
    if let Some(parent_pid) = parent_pid {
        match pidfd_open(parent_pid, PidfdFlags::empty()) {
            Ok(parent_fd) => {
                if std::os::unix::process::parent_id() != parent {
                    std::process::exit(0);
                }
                let mut fds = [PollFd::new(&parent_fd, PollFlags::IN)];
                loop {
                    match poll(&mut fds, None) {
                        // A pidfd becomes readable when the referenced process
                        // exits. The popup must not outlive its window manager.
                        Ok(_) => std::process::exit(0),
                        Err(Errno::INTR) => continue,
                        Err(error) => {
                            tracing::warn!(%error, "pidfd parent watch failed; using timed fallback");
                            break;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, "pidfd parent watch unavailable; using timed fallback");
            }
        }
    }

    while std::os::unix::process::parent_id() == parent {
        std::thread::sleep(Duration::from_millis(500));
    }
    std::process::exit(0);
}

/// Non-Linux Unix targets use the conservative, low-frequency fallback.
#[cfg(not(target_os = "linux"))]
fn watch_parent_exit(parent: u32) {
    while std::os::unix::process::parent_id() == parent {
        std::thread::sleep(Duration::from_millis(500));
    }
    std::process::exit(0);
}

/// Closes a popup when the user switches workspace.
///
/// dwm-rs publishes the tag set shown on every monitor in
/// `_DWM_RS_SELECTED_TAGS` on the root window. The popup watches it itself, so
/// it goes away on a workspace change even if the window manager could not
/// stop it.
pub(crate) struct WorkspaceWatch {
    root: Window,
    atom: Atom,
    last: Vec<u32>,
}

impl WorkspaceWatch {
    pub(crate) fn new(conn: &RustConnection, root: Window) -> Option<Self> {
        let atom = conn
            .intern_atom(false, b"_DWM_RS_SELECTED_TAGS")
            .ok()?
            .reply()
            .ok()?
            .atom;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .ok()?;
        let last = Self::read(conn, root, atom);
        Some(Self { root, atom, last })
    }

    fn read(conn: &RustConnection, root: Window, atom: Atom) -> Vec<u32> {
        conn.get_property(false, root, atom, AtomEnum::CARDINAL, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|values| values.collect()))
            .unwrap_or_default()
    }

    /// Whether `event` reports a different set of visible workspaces than the
    /// one the popup was opened on. Rewrites of the same value are ignored.
    pub(crate) fn changed(&mut self, conn: &RustConnection, event: &Event) -> bool {
        let Event::PropertyNotify(e) = event else {
            return false;
        };
        if e.window != self.root || e.atom != self.atom {
            return false;
        }
        let now = Self::read(conn, self.root, self.atom);
        if now == self.last {
            return false;
        }
        self.last = now;
        true
    }
}

impl Drop for PopupSession<'_> {
    fn drop(&mut self) {
        self.conn.ungrab_pointer(x11rb::CURRENT_TIME).ok();
        self.conn.ungrab_keyboard(x11rb::CURRENT_TIME).ok();
        self.conn
            .set_input_focus(
                self.previous_revert_to,
                self.previous_focus,
                x11rb::CURRENT_TIME,
            )
            .ok();
        self.conn.flush().ok();
    }
}

pub fn run(invocation: MenuInvocation) -> Result<()> {
    let mut apps = match invocation.mode {
        MenuMode::Apps => load_desktop_apps(),
        MenuMode::Commands => load_path_commands(),
    };
    apps.sort_by(|a, b| {
        a.name_lower
            .cmp(&b.name_lower)
            .then_with(|| a.name.cmp(&b.name))
    });

    let (conn, screen_num) = RustConnection::connect(None)?;
    let screen = conn.setup().roots[screen_num].clone();
    let root = screen.root;
    let area = invocation.geometry.unwrap_or_else(|| {
        Rect::new(
            0,
            0,
            u32::from(screen.width_in_pixels),
            u32::from(screen.height_in_pixels),
        )
    });

    let (x, y, width_u16, height_u16) = menu_rect(
        area,
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
        invocation.anchor_center,
    );
    let width = u32::from(width_u16);
    let max_height = u32::from(height_u16);
    let font = FontSet::load_sized(DEFAULT_CONFIG.font, Some(15.0))?;
    let row_h = font.height + ROW_PADDING * 2 + ROW_GAP;
    let input_h = OUTER_PAD * 2 + field_height(&font);
    let initial_height = desired_height(apps.len(), input_h, row_h, max_height);

    let gc = conn.generate_id()?;
    conn.create_gc(gc, root, &CreateGCAux::new())?;

    let window = conn.generate_id()?;
    conn.create_window(
        screen.root_depth,
        window,
        root,
        x,
        y,
        width_u16,
        initial_height as u16,
        0,
        WindowClass::INPUT_OUTPUT,
        screen.root_visual,
        &CreateWindowAux::new()
            .background_pixel(DEFAULT_CONFIG.colors.norm_bg)
            .override_redirect(1)
            .event_mask(
                EventMask::EXPOSURE
                    | EventMask::KEY_PRESS
                    | EventMask::BUTTON_PRESS
                    | EventMask::STRUCTURE_NOTIFY,
            ),
    )?;

    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_CLASS,
        AtomEnum::STRING,
        8,
        MENU_WM_CLASS.len() as u32,
        MENU_WM_CLASS,
    )?;
    conn.change_property(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        8,
        MENU_TITLE.len() as u32,
        MENU_TITLE,
    )?;
    conn.map_window(window)?;
    conn.configure_window(
        window,
        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
    )?;

    let map = keymap(&conn)?;
    let result = {
        let _session = PopupSession::acquire(
            &conn,
            window,
            EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
        )?;
        menu_loop(
            &conn,
            gc,
            window,
            &apps,
            invocation.mode.prompt(),
            &font,
            &map,
            width,
            initial_height,
            screen.root_depth,
            input_h,
            row_h,
            max_height,
        )
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_desktop_entries_use_st_rust() {
        let command = vec!["top".to_owned(), "-b".to_owned()];
        assert_eq!(
            terminal_argv(&command),
            vec![
                "st-rust".to_owned(),
                "-e".to_owned(),
                "top".to_owned(),
                "-b".to_owned()
            ]
        );
    }

    #[test]
    fn parses_cli() {
        let args = vec![
            "--menu".to_owned(),
            "apps".to_owned(),
            "--geometry".to_owned(),
            "10,20,400,500".to_owned(),
            "--anchor-center".to_owned(),
            "1234".to_owned(),
        ];
        let invocation = parse_cli(&args).unwrap().unwrap();
        assert_eq!(invocation.mode, MenuMode::Apps);
        assert_eq!(invocation.geometry, Some(Rect::new(10, 20, 400, 500)));
        assert_eq!(invocation.anchor_center, Some(1234));
        assert_eq!(
            parse_cli(&["--commands".to_owned()]).unwrap().unwrap().mode,
            MenuMode::Commands
        );
        assert!(parse_cli(&[
            "--menu".to_owned(),
            "apps".to_owned(),
            "--anchor-center".to_owned(),
        ])
        .unwrap()
        .is_err());
        assert!(parse_cli(&["--wm".to_owned()]).is_none());
    }

    #[test]
    fn parses_desktop_entry() {
        let entry = r#"
[Desktop Entry]
Type=Application
Name=Firefox
Exec=firefox %u
Keywords=web;browser;
Terminal=false
"#;
        let app = parse_desktop_entry(entry).expect("valid desktop entry");
        assert_eq!(app.name, "Firefox");
        assert_eq!(app.exec, "firefox");
        assert_eq!(app.argv, vec!["firefox"]);
        assert!(app.search.contains("browser"));
        assert!(!app.terminal);
    }

    #[test]
    fn skips_hidden_non_app_and_try_exec_failures() {
        let hidden = "[Desktop Entry]\nName=Hidden\nExec=hidden\nHidden=true\n";
        assert!(parse_desktop_entry(hidden).is_none());
        let missing =
            "[Desktop Entry]\nName=Missing\nExec=missing\nTryExec=definitely-not-a-real-binary\n";
        assert!(parse_desktop_entry(missing).is_none());
        let panel = "[Desktop Entry]\nType=Application\nName=Panel\nExec=panel\nNoDisplay=true\n";
        assert!(parse_desktop_entry(panel).is_none());
    }

    #[test]
    fn expands_field_codes() {
        assert_eq!(expand_exec("app %f %U %% %i"), "app %");
        assert_eq!(expand_exec("env FOO=1 app"), "env FOO=1 app");
    }

    #[test]
    fn splits_exec_without_a_shell() {
        assert_eq!(
            split_exec("app --title=\"My App\" \"two words\" plain\\ space don't"),
            vec!["app", "--title=My App", "two words", "plain space", "don't"]
        );
    }

    #[test]
    fn parses_working_directory() {
        let app = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nName=Gamma\nExec=gamma\nWorkingDirectory=/tmp/work\n",
        )
        .expect("valid desktop entry");
        assert_eq!(app.workdir, Some(PathBuf::from("/tmp/work")));
    }

    #[test]
    fn loader_recurses_and_dedups_by_desktop_id() {
        let base = std::env::temp_dir().join(format!("dwm-rs-menu-test-{}", std::process::id()));
        let top = base.join("applications");
        let sub = top.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let write = |path: &Path, name: &str| {
            std::fs::write(
                path,
                format!("[Desktop Entry]\nType=Application\nName={name}\nExec=run-{name}\n"),
            )
            .unwrap();
        };
        write(&top.join("same.desktop"), "Top");
        write(&sub.join("same.desktop"), "Sub");
        write(&top.join("other.desktop"), "Top");

        let apps = load_apps_from_dirs(&[top]);
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(apps.iter().filter(|a| a.name == "Top").count(), 2);
        assert_eq!(apps.iter().filter(|a| a.name == "Sub").count(), 1);
        assert_eq!(apps.len(), 3);
    }

    #[test]
    fn fuzzy_score_prefers_prefix_matches() {
        let fir: Vec<char> = "fir".chars().collect();
        let web: Vec<char> = "web".chars().collect();
        let firefox: Vec<char> = "firefox web browser".chars().collect();

        let prefix = fuzzy_score(&firefox, &fir).unwrap();
        let middle = fuzzy_score(&firefox, &web).unwrap();
        assert!(prefix > middle);

        let zzz: Vec<char> = "zzz".chars().collect();
        assert!(fuzzy_score(&firefox, &zzz).is_none());
    }

    #[test]
    fn maps_only_real_text_keysyms() {
        assert_eq!(keysym_to_char(0x0061), Some('a'));
        assert_eq!(keysym_to_char(XK_KP_0 + 7), Some('7'));
        assert_eq!(keysym_to_char(0x0101_f600), Some('😀'));
        assert_eq!(keysym_to_char(XK_UP), None);
    }

    #[test]
    fn empty_query_lists_everything_alphabetically() {
        let apps = vec![
            DesktopApp::new("zebra".into(), "z".into(), "zebra".into(), false),
            DesktopApp::new("alpha".into(), "a".into(), "alpha".into(), false),
        ];
        let ranked = ranked_indices(&apps, &[]);
        assert_eq!(ranked, vec![1, 0]);
    }

    #[test]
    fn mix_blends_channels() {
        assert_eq!(mix(0x00_0000, 0xff_ffff, 0.0), 0x00_0000);
        assert_eq!(mix(0x00_0000, 0xff_ffff, 1.0), 0xff_ffff);
        assert_eq!(mix(0x10_2030, 0x10_2030, 0.5), 0x10_2030);
        assert_eq!(mix(0x00_0000, 0x64_c8_fa, 0.5), 0x32_64_7d);
    }

    #[test]
    fn rounded_corners_only_touch_the_corners() {
        let mut px = vec![1u32; 10 * 10];
        round_corners(&mut px, 10, 10, 0, 0, 10, 10, 9);
        assert_eq!(px[0], 9);
        assert_eq!(px[9], 9);
        assert_eq!(px[90], 9);
        assert_eq!(px[99], 9);
        assert_eq!(px[5 * 10 + 5], 1);
    }

    #[test]
    fn names_sort_case_insensitively() {
        let apps = vec![
            DesktopApp::new("Zeta".into(), "z".into(), "zeta".into(), false),
            DesktopApp::new("alpha".into(), "a".into(), "alpha".into(), false),
            DesktopApp::new("Beta".into(), "b".into(), "beta".into(), false),
        ];
        assert_eq!(ranked_indices(&apps, &[]), vec![1, 2, 0]);
    }

    #[test]
    fn menu_window_is_400_pixels_wide() {
        let (x, y, width, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, None);
        assert_eq!(width, 400);
        assert_eq!(x, 760);
        // The launcher popup is top-centred, with the established 80 px
        // breathing room below the top edge / bar region.
        assert_eq!(y, 110);

        // On a monitor with a non-zero root origin, centring remains relative
        // to that monitor rather than the full desktop's left edge.
        let (second_x, second_y, _, _) =
            menu_rect(Rect::new(1920, 0, 1280, 1024), 3200, 1080, None);
        assert_eq!(second_x, 2360);
        assert_eq!(second_y, 80);

        let (anchored_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(1000));
        assert_eq!(anchored_x, 800);

        let (left_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(20));
        let (right_x, _, _, _) = menu_rect(Rect::new(0, 30, 1920, 1050), 1920, 1080, Some(1910));
        assert_eq!(left_x, 0);
        assert_eq!(right_x, 1520);
    }

    #[test]
    fn menu_height_tracks_result_count() {
        let three = desired_height(3, 50, 40, 560);
        let one = desired_height(1, 50, 40, 560);
        let none = desired_height(0, 50, 40, 560);
        let many = desired_height(100, 50, 40, 560);
        assert_eq!(three, 50 + 4 + 3 * 40);
        assert_eq!(one, 50 + 4 + 40);
        assert_eq!(none, one);
        assert_eq!(many, 560);
        assert_eq!(desired_height(3, 50, 40, 70), 70);
        assert!(one < three && three < many);
    }

    #[test]
    fn prompt_text_edits_at_the_caret() {
        let mut state = MenuState::new(&[]);
        state.insert('f', &[], 1);
        state.insert('i', &[], 1);
        state.move_cursor(-1);
        state.insert('r', &[], 1);
        assert_eq!(state.query, "fri");
        assert_eq!(state.prefix(), "fr");
        state.backspace(&[], 1);
        assert_eq!(state.query, "fi");
        state.move_cursor(i32::MAX);
        state.delete(&[], 1);
        state.clear_before(&[], 1);
        assert_eq!(state.query, "");
    }

    #[test]
    fn prompt_edit_helpers_handle_words_and_tails() {
        let mut state = MenuState::new(&[]);
        for c in "alpha beta".chars() {
            state.insert(c, &[], 1);
        }
        assert_eq!(state.query, "alpha beta");
        state.delete_word_before(&[], 1);
        assert_eq!(state.query, "alpha ");
        state.clear_after(&[], 1);
        assert_eq!(state.query, "alpha ");
        state.move_cursor(i32::MIN);
        state.clear_after(&[], 1);
        assert_eq!(state.query, "");
    }
}
