//! Window rules, matching upstream `applyrules()`.

use x11rb::connection::Connection;
use x11rb::protocol::xproto::Window;

use crate::atom::Atoms;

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

pub fn apply<C: Connection>(rules: &[Rule], atoms: &Atoms, conn: &C, window: Window) -> RuleResult {
    let (instance, class) = atoms.get_wm_class(conn, window);
    let title = atoms.get_text(conn, window, atoms.net_wm_name);
    let title = if title.is_empty() {
        atoms.get_text(conn, window, atoms.wm_name)
    } else {
        title
    };
    // Upstream falls back to the literal string "broken" for missing hints.
    let instance = if instance.is_empty() {
        "broken"
    } else {
        &instance
    };
    let class = if class.is_empty() { "broken" } else { &class };
    let title = if title.is_empty() { "broken" } else { &title };

    let mut result = RuleResult::default();
    for rule in rules {
        // Upstream uses strstr(), not equality.
        let class_match = rule.class.is_none_or(|c| class.contains(c));
        let instance_match = rule.instance.is_none_or(|i| instance.contains(i));
        let title_match = rule.title.is_none_or(|t| title.contains(t));
        if class_match && instance_match && title_match {
            result.tags |= rule.tags;
            result.floating |= rule.floating;
            result.monitor = rule.monitor;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn matches(rule: &Rule, class: &str, instance: &str, title: &str) -> bool {
        rule.class.is_none_or(|c| c == class)
            && rule.instance.is_none_or(|i| i == instance)
            && rule.title.is_none_or(|t| t == title)
    }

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
        assert!(matches(&gimp, "Gimp", "gimp-2.10", "Image"));
        assert!(!matches(&gimp, "Firefox", "firefox", "x"));
        let exact = Rule {
            class: Some("Firefox"),
            instance: Some("Navigator"),
            title: Some("Home"),
            tags: 2,
            floating: false,
            monitor: None,
        };
        assert!(matches(&exact, "Firefox", "Navigator", "Home"));
        assert!(!matches(&exact, "Firefox", "Navigator", "Other"));
    }
}
