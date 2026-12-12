//! Window rules: WM_CLASS/title matching applied when a window is managed.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;

use crate::atom::Atoms;
use crate::util::TAGMASK;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub class: Option<&'static str>,
    pub instance: Option<&'static str>,
    pub title: Option<&'static str>,
    /// 0 leaves the current tag selection untouched.
    pub tags: u32,
    pub floating: bool,
    /// `None` keeps the monitor chosen by the WM.
    pub monitor: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuleResult {
    pub tags: u32,
    pub floating: bool,
    pub monitor: Option<usize>,
}

pub fn rule_matches(rule: &Rule, class: &str, instance: &str, title: &str) -> bool {
    // Uses strstr(), not equality.
    rule.class.is_none_or(|c| class.contains(c))
        && rule.instance.is_none_or(|i| instance.contains(i))
        && rule.title.is_none_or(|t| title.contains(t))
}

pub fn apply<C: Connection>(rules: &[Rule], atoms: &Atoms, conn: &C, window: Window) -> RuleResult {
    let (instance, class) = atoms.get_wm_class(conn, window);
    let title = atoms.get_text(conn, window, atoms.net_wm_name);
    let title = if title.is_empty() {
        atoms.get_text(conn, window, atoms.wm_name)
    } else {
        title
    };

    // Falls back to the literal string "broken" for missing hints.
    let instance = if instance.is_empty() {
        "broken"
    } else {
        instance.as_str()
    };
    let class = if class.is_empty() {
        "broken"
    } else {
        class.as_str()
    };
    let title = if title.is_empty() {
        "broken"
    } else {
        title.as_str()
    };

    let mut result = RuleResult::default();
    for rule in rules {
        if rule_matches(rule, class, instance, title) {
            result.tags |= rule.tags & TAGMASK;
            result.floating |= rule.floating;
            if let Some(mon) = rule.monitor {
                result.monitor = Some(mon);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rule_matching() {
        let gimp = Rule {
            class: Some("Gimp"),
            instance: None,
            title: None,
            tags: 0,
            floating: true,
            monitor: None,
        };
        assert!(rule_matches(&gimp, "Gimp", "gimp-2.10", "Image"));
        assert!(!rule_matches(&gimp, "Firefox", "firefox", "x"));

        let substring = Rule {
            class: Some("Firefox"),
            instance: Some("Navigator"),
            title: Some("Home"),
            tags: 2,
            floating: false,
            monitor: Some(1),
        };
        assert!(rule_matches(
            &substring,
            "Mozilla Firefox",
            "Navigator",
            "My Home Page"
        ));
        assert!(!rule_matches(&substring, "Firefox", "Navigator", "Other"));
    }
}
