use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, Window};
use x11rb::rust_connection::RustConnection;

pub struct Rule {
    pub class: Option<&'static str>,
    pub instance: Option<&'static str>,
    pub tags: u32,
    pub floating: bool,
}

/// Apply rules. For v0.1 we only match WM_CLASS.
pub fn apply(
    rules: &[Rule],
    conn: &RustConnection,
    window: Window,
    _net_wm_window_type: Atom,
    _utf8_string: Atom,
) -> (u32, bool) {
    let mut tags = 1u32;
    let mut floating = false;

    let class_str = get_string_prop(conn, window, AtomEnum::WM_CLASS, AtomEnum::STRING.into());
    let (instance, class) = parse_wm_class(&class_str);

    for rule in rules {
        let class_match = rule.class.map_or(true, |c| class.as_deref() == Some(c));
        let inst_match  = rule.instance.map_or(true, |i| instance.as_deref() == Some(i));
        if class_match && inst_match {
            tags = rule.tags;
            floating = rule.floating;
        }
    }

    (tags, floating)
}

fn get_string_prop(
    conn: &RustConnection,
    window: Window,
    prop: AtomEnum,
    ty: Atom,
) -> String {
    conn.get_property(false, window, prop, ty, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).to_string())
        .unwrap_or_default()
}

fn parse_wm_class(s: &str) -> (Option<String>, Option<String>) {
    let mut parts = s.split('\0');
    let instance = parts.next().filter(|p| !p.is_empty()).map(str::to_string);
    let class = parts.next().filter(|p| !p.is_empty()).map(str::to_string);
    (instance, class)
}(false, window, prop, ty, 0, 1024) {
        if let Ok(reply) = cookie.reply() {
            return String::from_utf8_lossy(&reply.value).to_string();
        }
    }
    String::new()
}

fn parse_wm_class(s: &str) -> (Option<String>, Option<String>) {
    let mut parts = s.split('\0');
    let instance = parts.next().map(|s| s.to_string());
    let class = parts.next().map(|s| s.to_string());
    (instance, class)
}