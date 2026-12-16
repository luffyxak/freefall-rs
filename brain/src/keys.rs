//! Key names and combos (port of `freefall/act/keys.py`). Pure data.

pub const KEY_NAMES: &[&str] = &[
    "a", "s", "d", "f", "h", "g", "z", "x", "c", "v", "b", "q", "w", "e", "r", "y", "t", "o", "u", "i", "p", "l",
    "j", "k", "n", "m", "1", "2", "3", "4", "6", "5", "9", "7", "8", "0", "=", "+", "-", "]", "[", "'", ";", "\\",
    ",", "/", ".", "`", "return", "tab", "space", "delete", "escape", "forwarddelete", "home", "end", "pageup",
    "pagedown", "left", "right", "down", "up", "help", "capslock", "f1", "f2", "f3", "f4", "f5", "f6", "f7", "f8",
    "f9", "f10", "f11", "f12", "volumeup", "volumedown", "mute", "cmd", "shift", "option", "control", "fn",
    "rightcmd", "rightshift", "rightoption", "rightcontrol",
];

const ALIASES: &[(&str, &str)] = &[
    ("command", "cmd"),
    ("meta", "cmd"),
    ("super", "cmd"),
    ("win", "cmd"),
    ("⌘", "cmd"),
    ("rightwin", "rightcmd"),
    ("rightalt", "rightoption"),
    ("rightctrl", "rightcontrol"),
    ("alt", "option"),
    ("opt", "option"),
    ("⌥", "option"),
    ("ctrl", "control"),
    ("ctl", "control"),
    ("⌃", "control"),
    ("⇧", "shift"),
    ("enter", "return"),
    ("ret", "return"),
    ("↩", "return"),
    ("esc", "escape"),
    ("backspace", "delete"),
    ("bksp", "delete"),
    ("del", "forwarddelete"),
    ("pgup", "pageup"),
    ("pgdn", "pagedown"),
    ("page_up", "pageup"),
    ("page_down", "pagedown"),
    ("arrowleft", "left"),
    ("arrowright", "right"),
    ("arrowup", "up"),
    ("arrowdown", "down"),
    ("spacebar", "space"),
    ("minus", "-"),
    ("equal", "="),
    ("equals", "="),
    ("comma", ","),
    ("period", "."),
    ("slash", "/"),
    ("backslash", "\\"),
    ("semicolon", ";"),
    ("quote", "'"),
    ("backtick", "`"),
    ("grave", "`"),
    ("plus", "+"),
];

pub const MODIFIERS: &[&str] = &[
    "shift", "control", "option", "cmd", "fn", "rightshift", "rightcontrol", "rightoption", "rightcmd",
];

pub fn is_modifier(k: &str) -> bool {
    MODIFIERS.contains(&k)
}

fn known(k: &str) -> bool {
    KEY_NAMES.contains(&k)
}

/// Python's str.strip(): Unicode whitespace.
pub fn py_strip(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
}

/// Python's str.lower() for our purposes.
pub fn py_lower(s: &str) -> String {
    s.to_lowercase()
}

/// The canonical key name, or None if unknown.
pub fn normalize_key(name: &str) -> Option<String> {
    let k = py_lower(py_strip(name));
    if k.is_empty() {
        return None;
    }
    if k.chars().count() == 1 && known(&k) {
        return Some(k);
    }
    if cfg!(windows) && k == "delete" {
        return Some("forwarddelete".into());
    }
    let k = ALIASES.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string()).unwrap_or(k);
    known(&k).then_some(k)
}

/// "cmd+shift+t" -> ["cmd", "shift", "t"]; None if any key is unknown.
pub fn parse_combo(combo: &str) -> Option<Vec<String>> {
    let text = py_strip(combo);
    if text == "+" {
        return None;
    }
    let squeezed = text.replace(' ', "");
    let mut parts: Vec<String> = squeezed.split('+').map(String::from).collect();
    if parts.last().is_some_and(|p| p.is_empty()) && text.ends_with("++") {
        let n = parts.len();
        parts.truncate(n.saturating_sub(2));
        parts.push("+".into());
    }
    let mut keys = Vec::new();
    for p in parts {
        if p.is_empty() {
            return None;
        }
        keys.push(normalize_key(&p)?);
    }
    (!keys.is_empty()).then_some(keys)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn combos() {
        assert_eq!(parse_combo("cmd+shift+t").unwrap(), ["cmd", "shift", "t"]);
        assert_eq!(parse_combo("cmd++").unwrap(), ["cmd", "+"]);
        assert_eq!(parse_combo("Ctrl+Enter").unwrap(), ["control", "return"]);
        assert!(parse_combo("+").is_none());
        assert!(parse_combo("cmd+nope").is_none());
    }
}
