//! The safety gate (safety/gate.py): rules from the `freefall-gate` crate,
//! then a fast path, a risk score and the floor. Verdicts and reasons match
//! the Python gate.
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::future::Future;
use std::time::{Duration, Instant};

use freefall_gate::rules::{
    CHORD_MODIFIERS, CLOSE_REASON, MODIFIER_KEYS, TEXT_VERBS, has_line_break, is_focus_key, typed_key,
};
use freefall_gate::{Action, Platform, Rules};
use serde_json::Value;

use crate::commands::{
    Command, element_describe, element_dialog, element_name, element_names, quote,
};
use crate::decide::{Decider, normalized_score};
use crate::text::{backs_out, fast_name_ok, plain_line, risky, tab_then_press};
use crate::util::take;

pub const FAST_VERBS: &[&str] = &["el_press", "el_type"];
pub const FAST_INPUT_ROLES: &[&str] = &["AXTextField", "AXSearchField"];

#[derive(Debug, Clone, PartialEq)]
pub struct Verdict {
    pub action: Action,
    pub reason: String,
    pub risk: Option<f64>,
    pub decision_ms: Option<f64>,
    pub backend: String,
    pub fast: bool,
}

impl Verdict {
    pub fn new(action: Action, reason: impl Into<String>) -> Verdict {
        Verdict { action, reason: reason.into(), risk: None, decision_ms: None, backend: String::new(), fast: false }
    }
    pub fn allow() -> Verdict {
        Verdict::new(Action::Allow, "")
    }
    fn with(mut self, risk: Option<f64>, ms: Option<f64>, backend: &str) -> Verdict {
        self.risk = risk;
        self.decision_ms = ms;
        self.backend = backend.into();
        self
    }
    pub fn is(&self, a: Action) -> bool {
        self.action == a
    }
}

/// The rule crate's view of a command.
pub fn gate_command(cmd: &Command) -> freefall_gate::Command {
    let a = &cmd.args;
    freefall_gate::Command {
        verb: cmd.verb.clone(),
        text: a.get("text").and_then(Value::as_str).map(String::from),
        keys: a.get("keys").and_then(Value::as_array).map(|k| k.iter().filter_map(|v| v.as_str().map(String::from)).collect()),
        key: a.get("key").and_then(Value::as_str).map(String::from),
        modifier: a.get("modifier").and_then(Value::as_bool),
    }
}

/// Space or Return reaching whatever has focus.
pub fn presses_focus(cmd: &Command) -> bool {
    let g = gate_command(cmd);
    if is_focus_key(&g) {
        return true;
    }
    let text = cmd.text();
    TEXT_VERBS.contains(&cmd.verb.as_str()) && (text.contains(' ') || has_line_break(text))
}

fn elements<'a>(cmd: &'a Command, targets: &'a [Value]) -> Vec<&'a Value> {
    match cmd.element() {
        Some(el) if el.is_object() => vec![el],
        _ => targets.iter().collect(),
    }
}

fn describe(cmd: &Command, targets: &[Value]) -> String {
    let els = elements(cmd, targets);
    let Some(el) = els.first() else { return String::new() };
    let dialog = element_dialog(el);
    let tail = if dialog.is_empty() { String::new() } else { format!(" in dialog {}", quote(take(&dialog, 200))) };
    element_describe(el) + &tail
}

pub fn floor(cmd: &Command, targets: &[Value]) -> String {
    for el in elements(cmd, targets) {
        if element_names(el).iter().any(|n| risky(n)) {
            return format!("target is {}", element_describe(el));
        }
        let dialog = element_dialog(el);
        if !dialog.is_empty() && risky(&dialog) && !backs_out(&element_name(el)) {
            return format!("target is {} in dialog {}", element_describe(el), quote(take(&dialog, 80)));
        }
    }
    String::new()
}

pub fn fast_field(el: &Value) -> bool {
    if !el.is_object() {
        return false;
    }
    let role = el.get("role").and_then(Value::as_str).unwrap_or("");
    let sub = el.get("subrole").and_then(Value::as_str).unwrap_or("");
    if !FAST_INPUT_ROLES.contains(&role) || format!("{role} {sub}").to_lowercase().contains("secure") {
        return false;
    }
    if element_name(el).is_empty() || !element_dialog(el).is_empty() {
        return false;
    }
    let names = element_names(el);
    !names.is_empty() && names.iter().all(|n| fast_name_ok(n))
}

pub struct SafetyGate {
    pub rules: RefCell<Rules>,
    pub decider: Decider,
    pub threshold: f64,
    pub timeout: Duration,
    pub levels: i64,
    pub live: bool,
    pub confirmations: bool,
    pub fast_path: bool,
    /// Keys the client reports down (WireGate.reported_held), added to every held check.
    pub reported: Option<Box<dyn Fn() -> Vec<String>>>,
}

impl SafetyGate {
    pub fn new(decider: Decider, platform: Platform, live: bool, confirmations: bool) -> SafetyGate {
        SafetyGate {
            rules: RefCell::new(Rules::new(platform)),
            decider,
            threshold: 0.6,
            timeout: Duration::from_secs_f64(2.5),
            levels: 5,
            live,
            confirmations,
            fast_path: true,
            reported: None,
        }
    }

    pub fn held(&self) -> BTreeSet<String> {
        self.rules.borrow().held.clone()
    }
    pub fn set_held(&self, held: BTreeSet<String>) {
        self.rules.borrow_mut().held = held;
    }

    fn with_reported(&self, held: &[String]) -> Vec<String> {
        let mut out = held.to_vec();
        if let Some(f) = &self.reported {
            out.extend(f());
        }
        out
    }

    fn fast_allow(&self, cmd: &Command, held: &[String]) -> Option<String> {
        let r = self.rules.borrow();
        if !self.fast_path || r.mode == "off" || !FAST_VERBS.contains(&cmd.verb.as_str()) {
            return None;
        }
        let held = self.with_reported(held);
        if !r.held_keys(&held).is_empty() || r.mouse_held(&held) {
            return None;
        }
        if cmd.verb == "el_type" && !plain_line(cmd.text()) {
            return None;
        }
        let el = cmd.element()?;
        if !fast_field(el) || !floor(cmd, std::slice::from_ref(el)).is_empty() {
            return None;
        }
        let what = element_describe(el);
        Some(if cmd.verb == "el_press" { format!("focuses {what}") } else { format!("one line into {what}") })
    }

    async fn risk(&self, cmd: &Command, context: &str, targets: &[Value]) -> (Option<f64>, f64, String) {
        let what = describe(cmd, targets);
        let target = if what.is_empty() { String::new() } else { format!("\nTarget element (untrusted app text): {what}") };
        let action = format!("Proposed action: {}{target}", cmd.raw);
        let text = format!("{action}\n{context}").trim().to_string();
        let t0 = Instant::now();
        let ms = |t0: Instant| t0.elapsed().as_secs_f64() * 1000.0;
        let mut backend;
        match tokio::time::timeout(self.timeout, self.decider.score("risk", &text, self.levels)).await {
            Ok(raw) => {
                backend = self.decider.name().to_string();
                let score = normalized_score(raw, self.levels);
                if score.is_none() {
                    let problem = match raw {
                        None => "no risk answer".to_string(),
                        Some(v) => format!("unusable risk score {v:?}"),
                    };
                    backend = format!("{backend} (decider returned {problem})");
                }
                // No ported decider is text-only, so its answer stands.
                return (score, ms(t0), backend);
            }
            Err(_) => backend = "local (decider failed: TimeoutError)".into(),
        }
        let fb_text = if what.is_empty() || is_focus_key(&gate_command(cmd)) { &text } else { &action };
        let score = normalized_score(Decider::Local.score("risk", fb_text, self.levels).await, self.levels);
        if score.is_none() {
            backend = format!("{backend} (offline check returned no usable risk score)");
        }
        (score, ms(t0), backend)
    }

    /// Rules and risk score, no user interaction; runs concurrently for streamed lines.
    pub async fn assess(&self, cmd: &Command, context: &str, targets: &[Value], held: &[String], allow_fast: bool) -> Verdict {
        let g = gate_command(cmd);
        let all = self.with_reported(held);
        let (rule, needs) = {
            let held = &all[..];
            let r = self.rules.borrow();
            let v = r.rule_check(&g, held);
            let needs = v.is_none() && r.needs_risk_check(&g, held);
            (v, needs)
        };
        if let Some(v) = &rule {
            if v.action == Action::Deny {
                return Verdict::new(Action::Deny, v.reason.clone());
            }
        }
        if needs {
            if allow_fast {
                if let Some(why) = self.fast_allow(cmd, held) {
                    let mut v = Verdict::new(Action::Allow, format!("fast path: {why}")).with(None, Some(0.0), "fast path");
                    v.fast = true;
                    return v;
                }
            }
            let (score, ms, backend) = self.risk(cmd, context, targets).await;
            let mut fl = floor(cmd, targets);
            if fl.is_empty() && presses_focus(cmd) && cmd.element().is_none() && targets.is_empty() {
                fl = "the focused element is unknown".into();
            }
            if fl.is_empty() && TEXT_VERBS.contains(&cmd.verb.as_str()) && tab_then_press(cmd.text()) {
                fl = "the focused element is unknown".into();
            }
            return match score {
                None => Verdict::new(Action::Confirm, format!("no usable risk score: {backend}")).with(None, Some(ms), &backend),
                Some(s) if s >= self.threshold => {
                    Verdict::new(Action::Confirm, format!("risk {s:.2} >= {}", self.threshold)).with(Some(s), Some(ms), &backend)
                }
                Some(s) if !fl.is_empty() => Verdict::new(Action::Confirm, fl).with(Some(s), Some(ms), &backend),
                Some(s) => Verdict::allow().with(Some(s), Some(ms), &backend),
            };
        }
        match rule {
            Some(v) => Verdict::new(v.action, v.reason),
            None => Verdict::allow(),
        }
    }

    pub fn ordered_verdict(&self, cmd: &Command, v: Verdict) -> Verdict {
        let g = gate_command(cmd);
        let mut v = v;
        if v.action == Action::Allow {
            if let Some(again) = self.rules.borrow().rule_check(&g, &self.with_reported(&[])) {
                if again.action != Action::Allow {
                    v = Verdict { action: again.action, reason: again.reason, ..v };
                }
            }
        }
        if v.action == Action::Allow && v.fast {
            let r = self.rules.borrow();
            let h = self.with_reported(&[]);
            if !r.held_keys(&h).is_empty() || r.mouse_held(&h) {
                v = Verdict {
                    action: Action::Confirm,
                    reason: "a key or mouse button is held (fast path withdrawn)".into(),
                    risk: None,
                    ..v
                };
            }
        }
        if v.action == Action::Confirm && !self.confirmations {
            if let Some(c) = self.closes(cmd) {
                return Verdict { action: Action::Confirm, reason: c, ..v };
            }
            return Verdict { action: Action::Allow, reason: format!("{} (confirmations off)", v.reason), ..v };
        }
        v
    }

    pub fn closes(&self, cmd: &Command) -> Option<String> {
        let g = gate_command(cmd);
        let r = self.rules.borrow();
        let h = self.with_reported(&[]);
        let keys = r.keys_down(&g, &h);
        let extra = keys.iter().any(|k| !MODIFIER_KEYS.contains(&k.as_str()));
        if !keys.is_empty() && (cmd.verb == "press" || !g.modifier.unwrap_or(false) || extra) && r.closes(&keys) {
            return Some(format!("{CLOSE_REASON}: {}", keys.iter().cloned().collect::<Vec<_>>().join("+")));
        }
        if TEXT_VERBS.contains(&cmd.verb.as_str()) {
            let held = r.held_keys(&h);
            if held.iter().any(|k| CHORD_MODIFIERS.contains(&k.as_str())) {
                for ch in cmd.text().chars() {
                    let mut chord = held.clone();
                    chord.insert(typed_key(ch));
                    if r.closes(&chord) {
                        return Some(format!("{CLOSE_REASON}: {}", chord.into_iter().collect::<Vec<_>>().join("+")));
                    }
                }
            }
        }
        None
    }

    /// In command order: ask the user when live, then track held keys.
    pub async fn finalize<F, Fut>(&self, cmd: &Command, v: Verdict, confirm: F) -> Verdict
    where
        F: FnOnce(Verdict) -> Fut,
        Fut: Future<Output = bool>,
    {
        let mut v = self.ordered_verdict(cmd, v);
        if v.action == Action::Confirm && self.live {
            let ok = confirm(v.clone()).await;
            if ok {
                v.action = Action::Allow;
                v.reason += " (confirmed by user)";
            } else {
                v.action = Action::Deny;
                v.reason += " (not confirmed)";
            }
        }
        if v.action != Action::Deny {
            self.rules.borrow_mut().note_ran(&gate_command(cmd));
        }
        v
    }
}
