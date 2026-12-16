//! The gate's rule layer: hard deny and always-confirm rules (`rule_check`)
//! and which commands get a risk check (`needs_risk_check`). Port of
//! `SafetyGate.rule_check`, `needs_risk_check` and the key-combination
//! tables in `freefall/safety/gate.py`, verdict for verdict and reason
//! for reason (`tests/parity.rs`).
//!
//! Not here yet (later phases): the decider risk score, the name floor, the
//! fast path, ordered verdicts and confirmations.

use std::collections::BTreeSet;

use crate::deny::{deny_text, normalize_for_deny, windows_deny_text};

/// The client's OS (session.create `platform`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Macos,
    Windows,
    Linux,
}

impl Platform {
    pub fn parse(s: &str) -> Option<Platform> {
        match s {
            "macos" => Some(Platform::Macos),
            "windows" => Some(Platform::Windows),
            "linux" => Some(Platform::Linux),
            _ => None,
        }
    }

    /// The brain's own OS, for a client that names none.
    pub fn host() -> Platform {
        if cfg!(target_os = "windows") {
            Platform::Windows
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::Macos
        }
    }
}

/// One parsed command line, with the args the rules read. Keys are already
/// normalized by the parser (`cmd`, `control`, `option`, `return` ...).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Command {
    pub verb: String,
    /// `type` and `el_type`.
    pub text: Option<String>,
    /// `press`: the keys pressed together.
    pub keys: Option<Vec<String>>,
    /// `hold` and `release`: one key, `mouse`, or `all` (release).
    pub key: Option<String>,
    /// `hold`: the held key is a modifier.
    pub modifier: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Confirm,
    Deny,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Allow => "allow",
            Action::Confirm => "confirm",
            Action::Deny => "deny",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub action: Action,
    pub reason: String,
}

impl Verdict {
    pub fn new(action: Action, reason: impl Into<String>) -> Verdict {
        Verdict {
            action,
            reason: reason.into(),
        }
    }
}

// Move to Trash, Empty Trash, delete immediately: deleting files.
const CONFIRM_COMBOS: &[&[&str]] = &[
    &["cmd", "delete"],
    &["cmd", "shift", "delete"],
    &["cmd", "option", "delete"],
];
// Windows: Shift+Delete deletes files without the Recycle Bin.
const WINDOWS_CONFIRM_COMBOS: &[&[&str]] = &[&["shift", "forwarddelete"]];
// Quitting an app and closing a window or tab can lose unsaved work: these
// ask at any risk score, and also with confirmations off.
const CLOSE_COMBOS: &[&[&str]] = &[&["cmd", "q"], &["cmd", "w"]];
const WINDOWS_CLOSE_COMBOS: &[&[&str]] = &[
    &["option", "f4"],
    &["control", "f4"],
    &["control", "w"],
    &["control", "q"],
];
pub const CLOSE_REASON: &str = "quits or closes";
// Send shortcuts: Cmd+Return (Mail, Messages, Slack, Gmail, Outlook), Mail's
// Cmd+Shift+D; Windows and Linux: Ctrl+Enter and Alt+S.
const SEND_COMBOS: &[&[&str]] = &[&["cmd", "return"], &["cmd", "shift", "d"]];
const WINDOWS_SEND_COMBOS: &[&[&str]] = &[&["control", "return"], &["option", "s"]];
// Navigation, clipboard and view combos that cannot send, delete or buy.
const SAFE_COMBOS: &[&[&str]] = &[
    &["cmd", "l"],
    &["cmd", "t"],
    &["cmd", "f"],
    &["cmd", "c"],
    &["cmd", "a"],
    &["cmd", "z"],
    &["cmd", "space"],
    &["cmd", "tab"],
    &["cmd", "shift", "t"],
    &["cmd", "r"],
    &["cmd", "["],
    &["cmd", "]"],
    &["cmd", "="],
    &["cmd", "+"],
    &["cmd", "-"],
    &["shift", "tab"],
    &["cmd", "shift", "tab"],
    &["control", "tab"],
    &["control", "shift", "tab"],
];
const WINDOWS_SAFE_COMBOS: &[&[&str]] = &[
    &["control", "l"],
    &["control", "t"],
    &["control", "f"],
    &["control", "c"],
    &["control", "a"],
    &["control", "z"],
    &["control", "r"],
    &["control", "tab"],
    &["control", "="],
    &["control", "+"],
    &["control", "-"],
    &["shift", "tab"],
    &["option", "tab"],
    &["control", "shift", "tab"],
    &["control", "shift", "t"],
];
/// Space and Return press whatever has keyboard focus.
pub const FOCUS_KEYS: &[&str] = &["return", "space"];
pub const SAFE_KEYS: &[&str] = &[
    "up", "down", "left", "right", "tab", "escape", "pageup", "pagedown", "home", "end",
];
pub const MODIFIER_KEYS: &[&str] = &["cmd", "control", "option", "shift", "fn"];
pub const CHORD_MODIFIERS: &[&str] = &["cmd", "control", "option"];
pub const CHECK_VERBS: &[&str] = &[
    "click", "double", "drag", "type", "press", "el_press", "el_type", "open",
];
pub const TEXT_VERBS: &[&str] = &["type", "el_type"];
/// Characters that type as Return: line feed, carriage return, Enter
/// (U+0003), vertical tab, form feed, the file/group/record separators, next
/// line, and the Unicode line and paragraph separators.
pub const LINE_BREAKS: &[char] = &[
    '\n', '\r', '\x03', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
];

pub fn has_line_break(text: &str) -> bool {
    text.chars().any(|c| LINE_BREAKS.contains(&c))
}

/// rightcmd -> cmd (a right-hand modifier counts as the modifier).
fn unside(k: &str) -> String {
    match k.strip_prefix("right") {
        Some(rest) if k != "right" => rest.to_string(),
        _ => k.to_string(),
    }
}

/// The key a typed character goes down as, for chords under held keys.
pub fn typed_key(ch: char) -> String {
    if LINE_BREAKS.contains(&ch) {
        return "return".into();
    }
    match ch {
        ' ' => "space".into(),
        '\t' => "tab".into(),
        _ => ch.to_lowercase().collect(),
    }
}

fn set(keys: &[&str]) -> BTreeSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

fn subset(combo: &[&str], keys: &BTreeSet<String>) -> bool {
    combo.iter().all(|k| keys.contains(*k))
}

/// `press` or `hold` of Space or Return: it presses whatever has focus.
pub fn is_focus_key(cmd: &Command) -> bool {
    match cmd.verb.as_str() {
        "press" => cmd.keys.iter().flatten().any(|k| FOCUS_KEYS.contains(&k.as_str())),
        "hold" => cmd.key.as_deref().is_some_and(|k| FOCUS_KEYS.contains(&k)),
        _ => false,
    }
}

/// The rule layer of one gate (one session).
#[derive(Debug, Clone)]
pub struct Rules {
    pub platform: Platform,
    /// "mutating" (the default) or "off" (no risk checks; deny rules stay).
    pub mode: String,
    /// Keys and buttons held by lines that ran.
    pub held: BTreeSet<String>,
}

impl Rules {
    pub fn new(platform: Platform) -> Rules {
        Rules {
            platform,
            mode: "mutating".into(),
            held: BTreeSet::new(),
        }
    }

    fn pc(&self) -> bool {
        self.platform != Platform::Macos
    }

    fn confirm_combos(&self) -> impl Iterator<Item = &'static [&'static str]> {
        let pc: &[&[&str]] = if self.pc() { WINDOWS_CONFIRM_COMBOS } else { &[] };
        CONFIRM_COMBOS.iter().chain(pc).copied()
    }

    fn close_combos(&self) -> impl Iterator<Item = &'static [&'static str]> {
        let pc: &[&[&str]] = if self.pc() { WINDOWS_CLOSE_COMBOS } else { &[] };
        CLOSE_COMBOS.iter().chain(pc).copied()
    }

    /// Whether `keys` hold a quit or close shortcut.
    pub fn closes(&self, keys: &BTreeSet<String>) -> bool {
        self.close_combos().any(|c| subset(c, keys))
    }

    fn send_combos(&self) -> &'static [&'static [&'static str]] {
        if self.pc() { WINDOWS_SEND_COMBOS } else { SEND_COMBOS }
    }

    fn safe_combos(&self) -> &'static [&'static [&'static str]] {
        if self.pc() { WINDOWS_SAFE_COMBOS } else { SAFE_COMBOS }
    }

    /// Keys held down: by earlier planned lines (`held`) and by lines that ran.
    pub fn held_keys(&self, held: &[String]) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = held.iter().chain(&self.held).map(|k| unside(k)).collect();
        out.remove("mouse");
        out
    }

    pub fn mouse_held(&self, held: &[String]) -> bool {
        held.iter().chain(&self.held).any(|k| k == "mouse")
    }

    /// The keys a press or key hold puts down together, with the keys held.
    pub fn keys_down(&self, cmd: &Command, held: &[String]) -> BTreeSet<String> {
        let mut keys: BTreeSet<String> = match cmd.verb.as_str() {
            "press" => cmd.keys.iter().flatten().cloned().collect(),
            "hold" if cmd.key.as_deref() != Some("mouse") => cmd.key.iter().cloned().collect(),
            _ => return BTreeSet::new(),
        };
        keys.extend(self.held_keys(held));
        keys.iter().map(|k| unside(k)).collect()
    }

    fn combo(&self, keys: &BTreeSet<String>) -> Option<Verdict> {
        let combo = keys.iter().map(String::as_str).collect::<Vec<_>>().join("+");
        if self.confirm_combos().any(|c| subset(c, keys)) {
            return Some(Verdict::new(Action::Confirm, format!("deletes: {combo}")));
        }
        if self.closes(keys) {
            return Some(Verdict::new(Action::Confirm, format!("{CLOSE_REASON}: {combo}")));
        }
        if self.send_combos().iter().any(|c| subset(c, keys)) {
            return Some(Verdict::new(Action::Confirm, format!("sends: {combo}")));
        }
        None
    }

    /// Rules 1 and 2: hard deny and always-confirm, or None.
    pub fn rule_check(&self, cmd: &Command, held: &[String]) -> Option<Verdict> {
        if TEXT_VERBS.contains(&cmd.verb.as_str()) {
            let text = cmd.text.as_deref().unwrap_or("");
            // The Windows check reads the raw text: normalize_for_deny drops
            // backslashes, which are path separators on Windows.
            if deny_text(&normalize_for_deny(text)) || (self.platform == Platform::Windows && windows_deny_text(text)) {
                return Some(Verdict::new(Action::Deny, "dangerous shell text"));
            }
            if has_line_break(text) {
                // Typing this presses Return mid-text in whatever app has focus.
                return Some(Verdict::new(Action::Confirm, "multiline text presses Return"));
            }
            let held_now = self.held_keys(held);
            if held_now.iter().any(|k| CHORD_MODIFIERS.contains(&k.as_str())) {
                // Under a held Cmd, Control or Option each typed character
                // is a chord: `hold cmd`, `hold shift`, `type "d"` is Cmd+Shift+D.
                for ch in text.chars() {
                    let mut keys = held_now.clone();
                    keys.insert(typed_key(ch));
                    if let Some(v) = self.combo(&keys) {
                        return Some(v);
                    }
                }
            }
        }
        let keys = self.keys_down(cmd, held);
        let non_modifier = keys.iter().any(|k| !MODIFIER_KEYS.contains(&k.as_str()));
        if !keys.is_empty() && (cmd.verb == "press" || !cmd.modifier.unwrap_or(false) || non_modifier) {
            // A combo fires once a non-modifier key is down with it.
            return self.combo(&keys);
        }
        None
    }

    /// Whether the command gets a risk score (rule 3).
    pub fn needs_risk_check(&self, cmd: &Command, held: &[String]) -> bool {
        let on = self.mode != "off";
        let verb = cmd.verb.as_str();
        let key = cmd.key.as_deref();
        if on && (verb == "hold" || verb == "release") && key == Some("mouse") {
            // A button press, same risk as a click; the release is where a button fires.
            return true;
        }
        if on && verb == "release" && key == Some("all") && self.mouse_held(held) {
            return true; // `release all` lets go of the held mouse button too
        }
        if on && is_focus_key(cmd) {
            return true; // `hold return` presses the focused button like `press return`
        }
        if on && verb == "hold" && key != Some("mouse") {
            // A held key goes down like a press; a modifier or a navigation key alone does nothing.
            return !cmd.modifier.unwrap_or(false) && !key.is_some_and(|k| SAFE_KEYS.contains(&k));
        }
        if !on || !CHECK_VERBS.contains(&verb) {
            return false;
        }
        if verb == "press" {
            let keys: BTreeSet<String> = cmd.keys.iter().flatten().cloned().collect();
            let all_safe = keys.iter().all(|k| SAFE_KEYS.contains(&k.as_str()));
            let safe_combo = self.safe_combos().iter().any(|c| set(c) == keys);
            return !(all_safe || safe_combo);
        }
        true
    }

    /// After a verdict that is not deny: keep track of what the line holds.
    pub fn note_ran(&mut self, cmd: &Command) {
        match (cmd.verb.as_str(), cmd.key.as_deref()) {
            ("hold", Some(k)) => {
                self.held.insert(k.to_string());
            }
            ("release", Some("all")) => self.held.clear(),
            ("release", Some(k)) => {
                self.held.remove(k);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(keys: &[&str]) -> Command {
        Command {
            verb: "press".into(),
            keys: Some(keys.iter().map(|k| k.to_string()).collect()),
            ..Command::default()
        }
    }

    #[test]
    fn combos_on_each_platform() {
        let mac = Rules::new(Platform::Macos);
        let v = mac.rule_check(&press(&["cmd", "delete"]), &[]).unwrap();
        assert_eq!((v.action, v.reason.as_str()), (Action::Confirm, "deletes: cmd+delete"));
        assert!(mac.rule_check(&press(&["control", "return"]), &[]).is_none());
        let win = Rules::new(Platform::Windows);
        let v = win.rule_check(&press(&["rightcontrol", "return"]), &[]).unwrap();
        assert_eq!(v.reason, "sends: control+return");
        assert!(win.rule_check(&press(&["shift", "forwarddelete"]), &[]).is_some());
    }

    #[test]
    fn held_keys_make_chords_and_note_ran_tracks_them() {
        let mut r = Rules::new(Platform::Macos);
        let hold = Command {
            verb: "hold".into(),
            key: Some("cmd".into()),
            modifier: Some(true),
            ..Command::default()
        };
        assert!(r.rule_check(&hold, &[]).is_none());
        r.note_ran(&hold);
        assert_eq!(
            r.rule_check(&press(&["return"]), &[]).unwrap().reason,
            "sends: cmd+return"
        );
        let typed = Command {
            verb: "type".into(),
            text: Some("x\u{2028}".into()),
            ..Command::default()
        };
        assert_eq!(
            r.rule_check(&typed, &[]).unwrap().reason,
            "multiline text presses Return"
        );
        r.note_ran(&Command {
            verb: "release".into(),
            key: Some("all".into()),
            ..Command::default()
        });
        assert!(r.held.is_empty());
    }
}
