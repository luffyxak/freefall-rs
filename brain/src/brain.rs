//! The planner loop (brain/loop.py) joined with its session layer
//! (server/dispatch.py: SessionBrain, WireSink, WireGate).
//!
//! One turn: send the system prompt, context and screenshot to the model,
//! parse its reply line by line while it streams, start the safety check of
//! each line at once, and run the lines in order through a single
//! dispatcher. The client acts; the brain only plans and gates.
//!
//! Everything runs on one thread (a tokio LocalSet). State lives in
//! RefCells whose borrows are never held across an await.
use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;

use freefall_gate::rules::{FOCUS_KEYS, MODIFIER_KEYS};
use freefall_gate::{Action, Platform};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::commands::{
    Command, LineParser, MUTATING, Parsed, describe_command, element_name, is_coord_verb, is_element_ref_verb,
    is_guide_verb, quote, MAX_LABEL_CHARS, MAX_STROKES_PER_TURN, MAX_STROKE_POINTS, PIXELS,
};
use crate::decide::Decider;
use crate::draw::{self, DrawBudget};
use crate::elements::ElementTable;
use crate::frame::{ActionTiming, Frame, FrameRef};
use crate::gate::{SafetyGate, Verdict};
use crate::links::has_scheme;
use crate::prompt::{Context, PromptOptions, build_context, system_prompt};
use crate::provider::{Event, Msg, Provider};
use crate::session::{Session, monotonic};
use crate::text::leaves_field_at;
use crate::util::take;

pub type Timing = Rc<RefCell<ActionTiming>>;

pub const STOPPED_BEFORE_SEND: &str = "stopped_before_send";
pub const AX_FOCUS_FAILED: &str = "ax_focus_failed";
pub const MAX_RECOVERIES: usize = 2;
pub const FOCUS_REPORT_LAG_S: f64 = 1.2;
pub const LET_GO_TIMEOUT_S: f64 = 3.0;
pub const TEXT_ROLES: &[&str] = &["AXTextField", "AXTextArea", "AXSearchField", "AXComboBox", "field", "combobox"];
pub const CLIPBOARD_NOTICE: &str = "I copied a picture to your clipboard. It replaced what you had copied before.";

pub fn recovery_hint(code: &str) -> Option<&'static str> {
    Some(match code {
        "no_target_app" => {
            "no app is receiving input yet. Write open \"App name\" for the app you need, or click inside one of its windows first; system-wide shortcuts such as Spotlight do not work here."
        }
        "open_not_found" => {
            "no app or folder has that name on this computer. Use the exact app name, or do the job in an app that is already open."
        }
        "off_target_app" => {
            "this session is limited to one app, so another app or a folder cannot be opened. Do the task inside the shared app, or tell the user with say what you need them to share."
        }
        "element_disabled" => "that element is disabled right now. Look at the screenshot for what must happen first.",
        "off_target_element" => "that element is not in the app you are working in. Use the elements listed this turn.",
        "background_focus" => {
            "focusing that element would bring its app to the front, which Background mode never does. Click it by its position, or type into it with type #N; if it really needs focus, say so with say and ask the user to switch to Drive mode."
        }
        _ => return None,
    })
}

fn recoverable(error: &str, mode: &str) -> Option<&'static str> {
    if mode != "background" && mode != "dry-run" {
        return None;
    }
    recovery_hint(error.split(':').next().unwrap_or("").trim())
}

fn unside(k: &str) -> String {
    match k.strip_prefix("right") {
        Some(rest) if k != "right" => rest.to_string(),
        _ => k.to_string(),
    }
}

fn key_arg(cmd: &Command) -> &str {
    cmd.str("key")
}

/// A line after which keyboard focus may be somewhere else.
pub fn moves_focus(cmd: &Command) -> bool {
    match cmd.verb.as_str() {
        "el_focus" | "el_type" | "el_press" | "click" | "double" | "drag" | "open" | "type" => true,
        "hold" | "release" => key_arg(cmd) == "all" || !MODIFIER_KEYS.contains(&key_arg(cmd)),
        "press" => !cmd.keys().iter().all(|k| MODIFIER_KEYS.contains(&k.as_str())),
        _ => false,
    }
}

fn global_combos(platform: &str) -> &'static [&'static [&'static str]] {
    match platform {
        "windows" => &[
            &["cmd"],
            &["cmd", "s"],
            &["cmd", "r"],
            &["cmd", "tab"],
            &["control", "escape"],
            &["option", "tab"],
            &["option", "shift", "tab"],
        ],
        "linux" => &[
            &["cmd"],
            &["cmd", "space"],
            &["cmd", "tab"],
            &["option", "tab"],
            &["option", "shift", "tab"],
            &["option", "f2"],
        ],
        _ => &[&["cmd", "space"], &["cmd", "option", "space"], &["cmd", "tab"], &["cmd", "shift", "tab"]],
    }
}

/// A `press` of a system-wide shortcut on this platform.
pub fn global_shortcut(cmd: &Command, platform: &str) -> bool {
    if cmd.verb != "press" {
        return false;
    }
    let keys: BTreeSet<String> = cmd.keys().iter().map(|k| unside(k)).collect();
    global_combos(platform).iter().any(|c| {
        let set: BTreeSet<String> = c.iter().map(|s| s.to_string()).collect();
        set == keys
    })
}

pub fn same_app(opened: &str, front: &str) -> bool {
    let norm = |s: &str| {
        let s = s.trim().to_lowercase();
        s.strip_suffix(".app").unwrap_or(&s).trim().to_string()
    };
    let (a, b) = (norm(opened), norm(front));
    !a.is_empty() && !b.is_empty() && (a.contains(&b) || b.contains(&a) || b == "finder")
}

#[derive(Debug, Clone)]
pub struct BrainConfig {
    pub max_turns: usize,
    pub max_seconds: f64,
    pub max_tokens: u32,
    pub frames_per_turn: usize,
    pub app_response_timeout_s: f64,
    pub dry_run: bool,
    pub verify_done: bool,
    pub done_threshold: f64,
    pub coordinate_space: String,
    pub language: String,
    pub guide: bool,
    pub platform: String,
    pub draw: bool,
    pub draw_visible: bool,
    pub app_client: bool,
    pub background: bool,
}

impl Default for BrainConfig {
    fn default() -> Self {
        BrainConfig {
            max_turns: 6,
            max_seconds: 120.0,
            max_tokens: 600,
            frames_per_turn: 1,
            app_response_timeout_s: 1.5,
            dry_run: true,
            verify_done: true,
            done_threshold: 0.5,
            coordinate_space: "auto".into(),
            language: String::new(),
            guide: false,
            platform: "macos".into(),
            draw: true,
            draw_visible: false,
            app_client: false,
            background: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunResult {
    /// done | asked | unverified | max_turns | timeout | stopped | stuck | error
    pub status: String,
    pub summary: String,
    pub turns: usize,
    pub commands: usize,
    pub error: Option<String>,
    pub verified_p: Option<f64>,
    pub failed_model: String,
}

impl RunResult {
    fn new(status: &str) -> RunResult {
        RunResult { status: status.into(), ..Default::default() }
    }
}

#[derive(Debug, Default)]
pub struct ExecResult {
    pub posted_t: Option<f64>,
    pub posted_client_t: Option<f64>,
    pub error: Option<String>,
}

impl ExecResult {
    fn err(e: impl Into<String>) -> ExecResult {
        ExecResult { error: Some(e.into()), ..Default::default() }
    }
}

/// A pending or finished safety assessment.
pub enum Assess {
    Task(JoinHandle<Verdict>),
    Ready(Verdict),
}

impl Assess {
    fn cancel(self) {
        if let Assess::Task(h) = self {
            h.abort();
        }
    }
    async fn get(self) -> Verdict {
        match self {
            Assess::Ready(v) => v,
            Assess::Task(h) => h.await.unwrap_or_else(|_| Verdict::new(Action::Deny, "assessment cancelled")),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub targets: Vec<Value>,
    pub held: Vec<String>,
}

struct ExtraImage {
    frame: FrameRef,
    label: String,
}

#[derive(Default)]
struct St {
    task: String,
    /// Seconds spent waiting on the model this task (request to last token).
    model_s: f64,
    turn: usize,
    table: Option<ElementTable>,
    pointer_at: Option<(i64, i64)>,
    focus: Option<Value>,
    client_stale: bool,
    planned_held: BTreeSet<String>,
    hold_points: HashMap<(usize, usize), Option<(i64, i64)>>,
    held_at: Option<(i64, i64)>,
    releasing: bool,
    confirmed: Vec<String>,
    feedback: Vec<String>,
    transcript: Vec<String>,
    timings: Vec<Timing>,
    extra_images: Vec<ExtraImage>,
    done_summary: Option<String>,
    last_dispatch_t: Option<f64>,
    last_dispatch_client_t: Option<f64>,
    last_posted_client_t: Option<f64>,
    last_mutating_cmd: Option<Command>,
    changes_at_mutation: Option<u64>,
    seq_at_mutation: Option<u64>,
    watchers: Vec<JoinHandle<()>>,
    turn_mutated: bool,
    model_failed: bool,
    inspected: bool,
    showed: bool,
    refused_turn: bool,
    turn_strokes: usize,
    stroke_points: usize,
    stroke_capped: bool,
    opened: Option<String>,
    said: Vec<String>,
    turn_verbs: HashSet<String>,
    draw_budget: DrawBudget,
    turn_actions: Vec<String>,
    prev_actions: Vec<String>,
    repeat_streak: usize,
    repeat_blocked: Vec<String>,
    recoveries: usize,
}

pub struct Brain {
    pub s: Rc<Session>,
    pub provider: Option<Rc<Provider>>,
    pub decider: Decider,
    pub gate: Rc<SafetyGate>,
    pub cfg: BrainConfig,
    pub space: String,
    pub scripted: bool,
    pub use_elements: bool,
    pub hints: Vec<String>,
    killswitch: RefCell<Option<String>>,
    interrupted: Cell<bool>,
    clipboard_said: Cell<bool>,
    st: RefCell<St>,
}

impl Brain {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        s: Rc<Session>,
        provider: Option<Rc<Provider>>,
        decider: Decider,
        cfg: BrainConfig,
        scripted: bool,
        use_elements: bool,
        hints: Vec<String>,
        risk_threshold: f64,
        risk_timeout_s: f64,
        risk_check: &str,
        fast_path: bool,
    ) -> Rc<Brain> {
        let live = !cfg.dry_run;
        let platform = Platform::parse(&cfg.platform).unwrap_or(Platform::Macos);
        let mut gate = SafetyGate::new(decider.clone(), platform, live, s.confirmations.get());
        gate.threshold = risk_threshold;
        gate.timeout = std::time::Duration::from_secs_f64(risk_timeout_s.max(0.0));
        gate.fast_path = fast_path;
        gate.rules.borrow_mut().mode = if live { "mutating".into() } else { risk_check.to_string() };
        let weak = Rc::downgrade(&s);
        gate.reported = Some(Box::new(move || weak.upgrade().map(|s| s.reported_held()).unwrap_or_default()));
        gate.set_held(s.held.borrow().clone());
        let space = if cfg.coordinate_space != "auto" {
            cfg.coordinate_space.clone()
        } else {
            provider.as_ref().map(|p| p.coordinate_space().to_string()).unwrap_or_else(|| PIXELS.to_string())
        };
        Rc::new(Brain {
            s,
            provider,
            decider,
            gate: Rc::new(gate),
            cfg,
            space,
            scripted,
            use_elements,
            hints,
            killswitch: RefCell::new(None),
            interrupted: Cell::new(false),
            clipboard_said: Cell::new(false),
            st: RefCell::new(St::default()),
        })
    }

    // ---------------------------------------------------------------- state
    fn now(&self) -> f64 {
        self.s.clock.now()
    }
    fn stopped(&self) -> bool {
        self.killswitch.borrow().is_some()
    }
    fn trigger(&self, reason: &str) {
        let mut k = self.killswitch.borrow_mut();
        if k.is_none() {
            *k = Some(reason.to_string());
        }
    }
    /// A drawing event from the client while this brain plans (Brain.draw_event).
    pub fn draw_event(&self, kind: &str, ids: &[String], by: &str) {
        let mut st = self.st.borrow_mut();
        if kind == "cleared" {
            st.draw_budget.cleared();
        } else if kind == "dismissed" {
            st.draw_budget.dismissed(ids);
        }
        let line = crate::draw::feedback_line(kind, ids, by);
        if !st.feedback.contains(&line) {
            st.feedback.push(line);
        }
    }

    pub fn interrupt(&self) {
        self.interrupted.set(true);
    }
    fn stopping(&self) -> bool {
        (self.stopped() || self.interrupted.get()) && !self.st.borrow().releasing
    }
    pub fn confirmed(&self) -> Vec<String> {
        self.st.borrow().confirmed.clone()
    }
    /// Seconds this task spent waiting on the model.
    pub fn model_seconds(&self) -> f64 {
        self.st.borrow().model_s
    }

    pub fn said(&self) -> Vec<String> {
        self.st.borrow().said.clone()
    }
    pub fn timings(&self) -> Vec<Timing> {
        self.st.borrow().timings.clone()
    }
    fn feedback(&self, line: String) {
        self.st.borrow_mut().feedback.push(line);
    }
    fn confirm_line(&self, line: String) {
        self.st.borrow_mut().confirmed.push(line);
    }
    fn finish_timing(&self, t: &Timing) {
        self.st.borrow_mut().timings.push(t.clone());
    }
    fn not_run(&self, cmd: &Command) {
        if moves_focus(cmd) {
            self.st.borrow_mut().focus = None;
        }
    }
    fn context(&self) -> String {
        let st = self.st.borrow();
        let n = st.confirmed.len();
        format!("Task: {}\nRecent: {}", st.task, st.confirmed[n.saturating_sub(4)..].join("; "))
    }
    /// Session's held keys into the gate (WireGate shares session.held).
    fn held_in(&self) {
        self.gate.set_held(self.s.held.borrow().clone());
    }
    fn held_out(&self) {
        *self.s.held.borrow_mut() = self.gate.held();
    }

    fn frontmost_app(&self) -> Option<String> {
        self.s.state.borrow().get("frontmost_app").and_then(Value::as_str).map(String::from)
    }

    /// The client's last focus report, when it is newer than the last line that moved focus.
    fn client_focus(&self) -> Option<Value> {
        let s = &self.s;
        if s.state_t.get() < s.focus_moved_t.get() + FOCUS_REPORT_LAG_S {
            return None;
        }
        let state = s.state.borrow();
        let f = state.get("ax_focus")?.as_object()?;
        let after = cmd_serial(f.get("after_cmd"));
        if after < s.focus_moved_serial.get() as i64 || after > s.serial.get() as i64 {
            return None;
        }
        let clean = |k: &str| f.get(k).and_then(Value::as_str).map(clean_text).unwrap_or_default();
        let (role, title, context) = (clean("role"), clean("title"), clean("context"));
        if role.is_empty() {
            return None;
        }
        let mut el = Map::new();
        el.insert("role".into(), json!(take(&role, 64)));
        if !title.is_empty() {
            el.insert("title".into(), json!(title));
        }
        if !context.is_empty() {
            el.insert("dialog".into(), json!(context));
        }
        Some(Value::Object(el))
    }

    fn note_focus_moved(&self) {
        self.s.focus_moved_t.set(monotonic());
        self.s.focus_moved_serial.set(self.s.serial.get());
    }

    fn focused(&self) -> Vec<Value> {
        let (mut out, stale) = {
            let st = self.st.borrow();
            (st.focus.clone().into_iter().collect::<Vec<_>>(), st.client_stale)
        };
        if !stale {
            if let Some(f) = self.client_focus() {
                out.push(f);
            }
        }
        out
    }

    fn hit(table: Option<&ElementTable>, x: i64, y: i64) -> Option<(i64, Value)> {
        let table = table?;
        let mut best: Option<(i64, i64, &Value)> = None;
        for (n, el) in &table.elements {
            let g = |k: &str| el.get(k).and_then(Value::as_i64).unwrap_or(0);
            if g("x") <= x && x < g("x") + g("w") && g("y") <= y && y < g("y") + g("h") {
                let area = g("w") * g("h");
                if best.is_none_or(|(a, bn, _)| (area, *n) < (a, bn)) {
                    best = Some((area, *n, el));
                }
            }
        }
        best.map(|(_, n, el)| (n, el.clone()))
    }

    /// Where a line lands and the keys held before it, for the safety gate.
    /// Also advances the planned pointer, focus and held keys.
    fn plan(&self, cmd: &Command) -> Plan {
        let (v, a) = (cmd.verb.as_str(), &cmd.args);
        let keys = cmd.keys();
        let key = key_arg(cmd);
        let focus_key = (v == "press" && keys.iter().any(|k| FOCUS_KEYS.contains(&k.as_str())))
            || (v == "hold" && FOCUS_KEYS.contains(&key));
        let (held, mut out) = {
            let st = self.st.borrow();
            (st.planned_held.iter().cloned().collect::<Vec<_>>(), Vec::new())
        };
        let has_x = a.contains_key("x");
        {
            let st = self.st.borrow();
            let table = st.table.as_ref();
            if (v == "click" || v == "double") && has_x {
                out.push(Self::hit(table, cmd.int("x"), cmd.int("y")).map(|h| h.1));
            } else if v == "drag" {
                out.push(Self::hit(table, cmd.int("x2"), cmd.int("y2")).map(|h| h.1));
            } else if (v == "hold" || v == "release")
                && (key == "mouse" || (key == "all" && st.planned_held.contains("mouse")))
                && st.pointer_at.is_some()
            {
                let (x, y) = st.pointer_at.unwrap();
                out.push(Self::hit(table, x, y).map(|h| h.1));
            }
        }
        let typed_space = v == "type" && cmd.text().chars().any(|c| c == ' ' || c == '\n' || c == '\r');
        if out.is_empty() && !((v == "click" || v == "double") && has_x) && v != "drag" && (focus_key || typed_space) {
            let mouse_case = (v == "hold" || v == "release") && {
                let st = self.st.borrow();
                (key == "mouse" || (key == "all" && st.planned_held.contains("mouse"))) && st.pointer_at.is_some()
            };
            if !mouse_case {
                out.extend(self.focused().into_iter().map(Some));
            }
        }
        let targets: Vec<Value> = out.into_iter().flatten().collect();
        let mut st = self.st.borrow_mut();
        if matches!(v, "move" | "click" | "double" | "scroll") && has_x {
            st.pointer_at = Some((cmd.int("x"), cmd.int("y")));
        } else if v == "drag" {
            st.pointer_at = Some((cmd.int("x2"), cmd.int("y2")));
        }
        if v == "hold" && key == "mouse" {
            let p = st.pointer_at;
            let k = (st.turn, cmd.index);
            st.hold_points.insert(k, p);
            st.planned_held.insert("mouse".into());
        } else if v == "hold" {
            st.planned_held.insert(key.to_string());
        } else if v == "release" && key == "all" {
            st.planned_held.clear();
        } else if v == "release" {
            st.planned_held.remove(key);
        }
        if moves_focus(cmd) {
            st.client_stale = true;
            if (v == "el_type" || v == "type") && leaves_field_at(cmd.text()) >= 0 {
                st.focus = None;
            } else if v == "el_focus" || v == "el_type" {
                st.focus = a.get("element").cloned();
            } else if v == "type" {
            } else if matches!(v, "el_press" | "click" | "double") || focus_key {
                let el = if v == "el_press" { a.get("element").cloned() } else { targets.first().cloned() };
                st.focus = el.filter(|e| {
                    e.get("role").and_then(Value::as_str).is_some_and(|r| TEXT_ROLES.contains(&r))
                });
            } else {
                st.focus = None;
            }
        }
        Plan { targets, held }
    }

    fn spawn_assess(&self, cmd: &Command, plan: &Plan, allow_fast: bool) -> Assess {
        let gate = self.gate.clone();
        let (cmd, ctx, plan) = (cmd.clone(), self.context(), plan.clone());
        Assess::Task(tokio::task::spawn_local(async move {
            gate.assess(&cmd, &ctx, &plan.targets, &plan.held, allow_fast).await
        }))
    }

    // ------------------------------------------------------------ refusals
    fn refuses(&self, cmd: &Command) -> bool {
        let st = self.st.borrow();
        if self.cfg.background && !st.releasing && (st.refused_turn || global_shortcut(cmd, &self.cfg.platform)) {
            return true;
        }
        self.cfg.guide && !is_guide_verb(&cmd.verb)
    }

    fn refuse(&self, cmd: &Command, timing: &Timing, assessment: Option<Assess>) {
        self.not_run(cmd);
        if let Some(a) = assessment {
            a.cancel();
        }
        {
            let mut t = timing.borrow_mut();
            t.dispatched_t = Some(self.now());
            t.extra.insert("verdict".into(), json!("deny"));
        }
        let w = cmd.as_written().to_string();
        if self.cfg.background && !self.cfg.guide {
            let mut st = self.st.borrow_mut();
            if st.refused_turn {
                st.confirmed.push(format!("{w} (skipped: an earlier line was refused)"));
            } else {
                st.refused_turn = true;
                st.confirmed.push(format!("{w} (refused: background mode)"));
                let how = if self.cfg.app_client && self.cfg.platform == "macos" {
                    "To launch or switch to an app write open \"App Name\"."
                } else {
                    "Work inside the app you are given, or click inside one of its windows."
                };
                st.feedback.push(format!(
                    "{w} refused: in Background mode keys reach only the app in front, so system shortcuts (app search, the app switcher) do nothing. {how} The rest of that turn was skipped."
                ));
            }
            drop(st);
            self.finish_timing(timing);
            return;
        }
        self.confirm_line(format!("{w} (refused: guide mode never acts)"));
        self.feedback(format!(
            "{w} refused: Guide mode never acts. Show it with point, circle or arrow and let the user do it."
        ));
    }

    fn draw_refusal(&self, cmd: &Command) -> Option<String> {
        if !self.cfg.draw && !draw::is_legacy(cmd) {
            return Some("this client cannot draw that; use say, point, or plain circle, arrow and highlight lines without labels, ids or options".into());
        }
        let now = self.now();
        self.st.borrow_mut().draw_budget.check(cmd, now)
    }

    fn refuses_draw(&self, cmd: &Command, timing: &Timing, assessment: &mut Option<Assess>) -> bool {
        if !draw::is_any_draw_verb(&cmd.verb) {
            return false;
        }
        timing.borrow_mut().extra.insert("draw_checked".into(), json!(true));
        let Some(why) = self.draw_refusal(cmd) else { return false };
        if let Some(a) = assessment.take() {
            a.cancel();
        }
        {
            let mut t = timing.borrow_mut();
            t.dispatched_t = Some(self.now());
            t.extra.insert("verdict".into(), json!("deny"));
            t.extra.insert("soft".into(), json!(true));
        }
        let w = cmd.as_written();
        self.confirm_line(format!("{w} (not drawn: {why})"));
        self.feedback(format!("{w} not drawn: {why}"));
        self.finish_timing(timing);
        true
    }

    fn stroke_limit(&self, cmd: &Command) -> Option<String> {
        let mouse_held = self.st.borrow().held_at.is_some() || self.gate_mouse_held();
        let mut st = self.st.borrow_mut();
        let key = key_arg(cmd);
        if st.stroke_capped {
            if cmd.verb == "release" && (key != "mouse" || mouse_held) {
                return None;
            }
            return Some("an earlier line went past the drawing limit".into());
        }
        if cmd.verb == "drag" || (cmd.verb == "hold" && key == "mouse") {
            if st.turn_strokes >= MAX_STROKES_PER_TURN {
                return Some(format!("more than {MAX_STROKES_PER_TURN} strokes in one turn"));
            }
            st.turn_strokes += 1;
            if cmd.verb == "hold" {
                st.stroke_points = 0;
            }
        } else if cmd.verb == "move" && mouse_held {
            if st.stroke_points >= MAX_STROKE_POINTS {
                return Some(format!("more than {MAX_STROKE_POINTS} move points in one stroke"));
            }
            st.stroke_points += 1;
        }
        None
    }

    fn gate_mouse_held(&self) -> bool {
        let r = self.gate.rules.borrow();
        let reported = self.s.reported_held();
        r.mouse_held(&reported)
    }

    fn skips_past_stroke_limit(&self, cmd: &Command, timing: &Timing, assessment: &mut Option<Assess>) -> bool {
        timing.borrow_mut().extra.insert("stroke_checked".into(), json!(true));
        let Some(why) = self.stroke_limit(cmd) else { return false };
        let first = {
            let mut st = self.st.borrow_mut();
            let first = !st.stroke_capped;
            st.stroke_capped = true;
            first
        };
        self.not_run(cmd);
        if let Some(a) = assessment.take() {
            a.cancel();
        }
        if cmd.verb == "hold" && key_arg(cmd) == "mouse" {
            let mut st = self.st.borrow_mut();
            let k = (st.turn, cmd.index);
            st.hold_points.remove(&k);
            st.planned_held.remove("mouse");
        }
        {
            let mut t = timing.borrow_mut();
            t.dispatched_t = Some(self.now());
            t.extra.insert("verdict".into(), json!("deny"));
            t.extra.insert("soft".into(), json!(true));
            t.extra.insert("stroke_limit".into(), json!(true));
        }
        let w = cmd.as_written();
        self.confirm_line(format!("{w} (skipped: {why})"));
        if first {
            self.feedback(format!(
                "{w} and the rest of that turn were skipped: {why}. One turn draws at most {MAX_STROKES_PER_TURN} strokes and {MAX_STROKE_POINTS} move points in one stroke; look at the new screenshot and draw the rest now."
            ));
        }
        self.finish_timing(timing);
        true
    }

    fn skip_stopped(&self, cmd: &Command, timing: &Timing, held: Option<BTreeSet<String>>) {
        {
            let mut t = timing.borrow_mut();
            t.dispatched_t = Some(self.now());
            t.extra.insert("skipped".into(), json!("interrupted"));
        }
        if let Some(h) = held {
            if h != self.gate.held() {
                self.gate.set_held(h);
                self.held_out();
            }
        }
        {
            let mut st = self.st.borrow_mut();
            if MUTATING.contains(&cmd.verb.as_str()) && st.turn_actions.last().map(String::as_str) == Some(cmd.as_written()) {
                st.turn_actions.pop();
            }
            if draw::is_any_draw_verb(&cmd.verb) {
                st.draw_budget.release(cmd);
            }
            if cmd.verb == "hold" && key_arg(cmd) == "mouse" {
                st.planned_held.remove("mouse");
            }
        }
        self.not_run(cmd);
        self.confirm_line(format!("{} (skipped: interrupted)", cmd.as_written()));
        self.finish_timing(timing);
    }

    fn repeats(&self, cmd: &Command) -> bool {
        let mut st = self.st.borrow_mut();
        let i = st.turn_actions.len();
        st.turn_actions.push(cmd.as_written().to_string());
        st.repeat_streak >= 1 && st.prev_actions.len() > i && st.turn_actions[..] == st.prev_actions[..=i]
    }

    fn snap(&self, cmd: Command) -> Command {
        if cmd.verb != "point_at" {
            return cmd;
        }
        let st = self.st.borrow();
        let Some(table) = st.table.as_ref() else { return cmd };
        let Some((n, el)) = Self::hit(Some(table), cmd.int("x"), cmd.int("y")) else { return cmd };
        let given = cmd.str("label").to_string();
        let label = if given.is_empty() { take(&element_name(&el), MAX_LABEL_CHARS).to_string() } else { given.clone() };
        let line = format!("point #{n}") + &if given.is_empty() { String::new() } else { format!(" {}", quote(&given)) };
        let mut args = Map::new();
        args.insert("el".into(), json!(n));
        args.insert("element".into(), el);
        args.insert("table".into(), json!(table.table));
        args.insert("label".into(), json!(label));
        let mut c = Command::new("el_point", args, line, cmd.index);
        c.source = Some(cmd.as_written().to_string());
        c
    }

    fn task_cmd(&self, cmd: &Command) {
        let op = cmd.str("op");
        let mut tasks = self.s.tasks.borrow_mut();
        let line = match op {
            "add" => {
                let t = tasks.add(cmd.text(), false);
                format!("task #{} added ({})", t.id, t.status)
            }
            "activate" => {
                let id = cmd.int("id");
                let ok = tasks.activate(id).is_some();
                format!("task #{id} {}", if ok { "activated" } else { "not found" })
            }
            "done" => {
                let id = cmd.int("id");
                let ok = tasks.done(id).is_some();
                format!("task #{id} {}", if ok { "done" } else { "not found" })
            }
            _ => return,
        };
        drop(tasks);
        self.feedback(line);
    }

    fn inspect(&self, cmd: &Command, frame: &Frame) {
        let (x, y, w, h) = (cmd.int("x"), cmd.int("y"), cmd.int("w"), cmd.int("h"));
        let (left, top) = (x.max(0), y.max(0));
        let (right, bottom) = (frame.width.min(x + w), frame.height.min(y + h));
        if right <= left || bottom <= top {
            self.feedback("inspect failed: region outside the screenshot".into());
            return;
        }
        let out = (|| -> Result<(Vec<u8>, u32, u32), String> {
            let img = image::load_from_memory(&frame.jpeg).map_err(|e| e.to_string())?;
            let mut crop = img.crop_imm(left as u32, top as u32, (right - left) as u32, (bottom - top) as u32);
            let scale = (640.0 / (crop.width().max(crop.height()).max(1)) as f64).min(4.0);
            if scale > 1.0 {
                let (nw, nh) = ((crop.width() as f64 * scale) as u32, (crop.height() as f64 * scale) as u32);
                crop = crop.resize_exact(nw, nh, image::imageops::FilterType::Triangle);
            }
            let rgb = crop.to_rgb8();
            let mut buf = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, 80)
                .encode_image(&rgb)
                .map_err(|e| e.to_string())?;
            Ok((buf, rgb.width(), rgb.height()))
        })();
        match out {
            Ok((jpeg, w, h)) => {
                let f = Frame {
                    jpeg: Rc::new(jpeg),
                    width: w as i64,
                    height: h as i64,
                    t: frame.t,
                    seq: 0,
                    changed: false,
                    meta: RefCell::new(Map::new()),
                };
                self.st.borrow_mut().extra_images.push(ExtraImage {
                    frame: Rc::new(f),
                    label: format!("inspect ({left}, {top}, {right}, {bottom})"),
                });
            }
            Err(e) => self.feedback(format!("inspect failed: {e}")),
        }
    }

    // -------------------------------------------------------------- dispatch
    /// SessionBrain._dispatch: a command id, the overlay preview, the gate and
    /// the client's acknowledgement, then stop or recover on a refusal.
    pub async fn dispatch(
        self: &Rc<Self>,
        cmd: Command,
        timing: Timing,
        frame: &FrameRef,
        assessment: Option<Assess>,
        plan: Option<Plan>,
    ) {
        let s = self.s.clone();
        if cmd.verb == "point" || self.refuses(&cmd) {
            self.base_dispatch(cmd, timing, frame, assessment, plan).await;
            return;
        }
        let mut assessment = assessment;
        if self.stopping() {
            self.not_run(&cmd);
            if let Some(a) = assessment {
                a.cancel();
            }
            return;
        }
        if self.refuses_draw(&cmd, &timing, &mut assessment) {
            return;
        }
        if self.skips_past_stroke_limit(&cmd, &timing, &mut assessment) {
            return;
        }
        s.serial.set(s.serial.get() + 1);
        let cmd_id = format!("c_{:012}", s.serial.get());
        *s.cmd_id.borrow_mut() = cmd_id.clone();
        let preview = if MUTATING.contains(&cmd.verb.as_str()) && cmd.verb != "copy" && s.mode() != "guide" {
            target(&cmd, frame)
        } else {
            None
        };
        match &preview {
            Some(p) => s.emit("computer.safety.started", json!({"cmd_id": cmd_id, "target": p, "frame_seq": frame.seq})),
            None => s.emit("computer.safety.started", json!({"cmd_id": cmd_id})),
        }
        self.base_dispatch(cmd.clone(), timing.clone(), frame, assessment, plan).await;
        if preview.is_some() && *s.sent_cmd_id.borrow() != cmd_id {
            s.emit("computer.safety.finished", json!({"cmd_id": cmd_id, "withdrawn": true}));
        }
        let current = s.cmd_id.borrow().clone();
        timing.borrow_mut().extra.insert("cmd_id".into(), json!(current));
        self.report(&timing);
        let (skipped, error, verdict) = {
            let t = timing.borrow();
            (
                t.extra.contains_key("repeat_skipped") || t.extra.contains_key("skipped"),
                t.error().map(String::from),
                t.verdict().to_string(),
            )
        };
        if skipped {
            return;
        }
        if error.is_some() && draw::is_any_draw_verb(&cmd.verb) {
            return;
        }
        if error.is_some() || verdict == "deny" {
            {
                let mut st = self.st.borrow_mut();
                st.done_summary = None;
                st.refused_turn = true;
            }
            self.interrupt();
            let error = error.unwrap_or_default();
            if error == "stale_target" {
                let seq = frame.seq;
                if s.ring.wait_for(|f| f.seq > seq, 5.0).await.is_none() {
                    self.trigger("no fresh frame");
                }
            } else if let Some(hint) = recoverable(&error, &s.mode()).filter(|_| self.st.borrow().recoveries < MAX_RECOVERIES) {
                self.st.borrow_mut().recoveries += 1;
                let code = error.split(':').next().unwrap_or("");
                self.feedback(format!("{} did not run ({code}): {hint}", cmd.raw));
            } else {
                self.trigger("command failed or denied");
            }
        } else if cmd.verb == "note" {
            s.publish_tasks(None);
        } else if MUTATING.contains(&cmd.verb.as_str()) {
            self.st.borrow_mut().recoveries = 0;
        }
    }

    fn report(&self, timing: &Timing) {
        let t = timing.borrow();
        let c = t.clocks();
        self.s.emit(
            "clock.report",
            json!({
                "cmd_id": t.extra.get("cmd_id").cloned().unwrap_or(Value::Null),
                "obs": c[0], "net": c[1], "inf": c[2], "line": c[3], "disp": c[4], "app": c[5], "fb": c[6],
            }),
        );
    }

    /// Re-send clocks that gained app response or feedback since.
    fn report_updates(&self) {
        for t in self.timings() {
            let key = {
                let tb = t.borrow();
                let Some(app) = tb.app_response_t else { continue };
                json!([app, tb.feedback_t])
            };
            if t.borrow().extra.get("reported") != Some(&key) {
                self.report(&t);
                t.borrow_mut().extra.insert("reported".into(), key);
            }
        }
    }

    async fn ask(self: &Rc<Self>, cmd: &Command, v: &Verdict) -> bool {
        let s = &self.s;
        let key = crate::util::hex_id(16);
        s.label("Waiting for you");
        let target = if let Some(rest) = v.reason.strip_prefix("target is ") {
            rest.to_string()
        } else if v.reason.starts_with("the focused element") {
            v.reason.clone()
        } else {
            String::new()
        };
        let what = if target.is_empty() { describe_command(cmd) } else { format!("{} ({target})", cmd.raw) };
        let held = s.held.borrow().clone();
        let summary = if held.is_empty() {
            what
        } else {
            format!("{what} (held: {})", held.into_iter().collect::<Vec<_>>().join(", "))
        };
        let cmd_id = s.cmd_id.borrow().clone();
        let mut data = Map::new();
        data.insert("confirm_id".into(), json!(key));
        data.insert("cmd_id".into(), json!(cmd_id));
        data.insert("summary".into(), json!(summary));
        data.insert("countdown_s".into(), json!(60));
        let approved = s.request(&key, "confirm.request", 60.0, data).await;
        s.label("Working");
        approved == Some(Value::Bool(true))
    }

    async fn finalize(self: &Rc<Self>, cmd: &Command, assessed: Verdict) -> Verdict {
        self.held_in();
        let v = self.gate.ordered_verdict(cmd, assessed);
        // Upstream reports the gate's verdict before it asks the user, so a
        // confirm shows as outcome "confirm" and the answer is not reported.
        let outcome = if v.action == Action::Deny { "block" } else { action_name(v.action) };
        let cmd_id = self.s.cmd_id.borrow().clone();
        self.s.emit(
            "computer.safety.finished",
            json!({"cmd_id": cmd_id, "outcome": outcome, "risk": v.risk, "reason": v.reason}),
        );
        let mut out = v.clone();
        if v.action == Action::Confirm && self.gate.live {
            let ok = self.ask(cmd, &v).await;
            if ok {
                out.action = Action::Allow;
                out.reason += " (confirmed by user)";
            } else {
                out.action = Action::Deny;
                out.reason += " (not confirmed)";
            }
        }
        self.held_in_keep(&out, cmd);
        out
    }

    /// After the user answered: re-read the held keys (a stop may have cleared
    /// them) and track what this line holds.
    fn held_in_keep(&self, v: &Verdict, cmd: &Command) {
        self.held_in();
        if v.action != Action::Deny {
            self.gate.rules.borrow_mut().note_ran(&crate::gate::gate_command(cmd));
        }
        self.held_out();
    }

    /// Brain._dispatch: gate and run one line.
    async fn base_dispatch(
        self: &Rc<Self>,
        cmd: Command,
        timing: Timing,
        frame: &FrameRef,
        assessment: Option<Assess>,
        plan: Option<Plan>,
    ) {
        let mut assessment = assessment;
        if self.stopping() {
            self.not_run(&cmd);
            self.confirm_line(format!("{} (skipped: interrupted)", cmd.as_written()));
            if let Some(a) = assessment {
                a.cancel();
            }
            return;
        }
        self.st.borrow_mut().turn_verbs.insert(cmd.verb.clone());
        if self.refuses(&cmd) {
            self.refuse(&cmd, &timing, assessment);
            return;
        }
        let (dc, sc) = {
            let t = timing.borrow();
            (t.extra.contains_key("draw_checked"), t.extra.contains_key("stroke_checked"))
        };
        if !dc && self.refuses_draw(&cmd, &timing, &mut assessment) {
            return;
        }
        if !sc && self.skips_past_stroke_limit(&cmd, &timing, &mut assessment) {
            return;
        }
        let w = cmd.as_written().to_string();
        if MUTATING.contains(&cmd.verb.as_str()) && self.repeats(&cmd) {
            self.not_run(&cmd);
            if let Some(a) = assessment {
                a.cancel();
            }
            // Close the client's pending check without asking or posting the action.
            self.finalize(&cmd, Verdict::new(Action::Deny, "repeated action")).await;
            {
                let mut t = timing.borrow_mut();
                t.dispatched_t = Some(self.now());
                t.extra.insert("verdict".into(), json!("deny"));
                t.extra.insert("repeat_skipped".into(), json!(true));
            }
            {
                let mut st = self.st.borrow_mut();
                let shown = if cmd.verb == "type" || cmd.verb == "el_type" { "type [redacted]".to_string() } else { w.clone() };
                st.repeat_blocked.push(shown);
                st.confirmed.push(format!("{w} (skipped: the same action already ran in the last two turns)"));
            }
            self.finish_timing(&timing);
            return;
        }
        {
            let mut st = self.st.borrow_mut();
            st.showed = true;
            if cmd.verb == "inspect" {
                st.inspected = true;
            }
        }
        let cmd = self.snap(cmd);
        if cmd.verb == "point" {
            if let Some(a) = assessment.take() {
                a.cancel();
            }
            let mut t = timing.borrow_mut();
            t.extra.insert("verdict".into(), json!("allow"));
            t.dispatched_t = Some(self.now());
            t.extra.insert("error".into(), json!("no_pointer"));
            drop(t);
            self.confirm_line(format!("{} (error: no pointer lane)", cmd.raw));
            self.feedback("point is unavailable here: it needs FREEFALL_POINTER and a client with a target app. Use click/move/scroll lines instead.".into());
            self.finish_timing(&timing);
            return;
        }
        let note_task_id = if cmd.verb == "note" { self.s.tasks.borrow().active().map(|t| t.id) } else { None };
        match cmd.verb.as_str() {
            "task" => self.task_cmd(&cmd),
            "say" | "answer" | "el_answer" => self.st.borrow_mut().said.push(cmd.text().to_string()),
            "inspect" => self.inspect(&cmd, frame),
            "done" => {
                let t = cmd.text();
                self.st.borrow_mut().done_summary = Some(if t.is_empty() { "done".into() } else { t.to_string() });
            }
            _ => {}
        }
        let mut plan = plan;
        let assessment = match assessment {
            Some(a) => a,
            None => {
                let p = self.plan(&cmd);
                let a = self.spawn_assess(&cmd, &p, true);
                plan = Some(p);
                a
            }
        };
        let key = key_arg(&cmd).to_string();
        let mouse = (cmd.verb == "hold" || cmd.verb == "release") && key == "mouse";
        let hold_at = if mouse && cmd.verb == "hold" {
            let mut st = self.st.borrow_mut();
            let k = (st.turn, cmd.index);
            st.hold_points.remove(&k).flatten()
        } else {
            None
        };
        self.held_in();
        let held_before = self.gate.held();
        let mut verdict = if mouse && cmd.verb == "hold" && hold_at.is_none() {
            assessment.cancel();
            self.feedback(format!(
                "{w} refused: move the pointer to the start point first (move X Y), then hold mouse."
            ));
            // Upstream refuses this line before the gate reports, so no
            // computer.safety.finished goes out for it.
            Verdict::new(Action::Deny, "hold mouse needs a move or click first, so a refused release can let go safely")
        } else {
            let a = assessment.get().await;
            self.finalize(&cmd, a).await
        };
        set_verdict(&timing, &verdict, true);
        if verdict.action == Action::Deny {
            if draw::is_any_draw_verb(&cmd.verb) {
                self.st.borrow_mut().draw_budget.release(&cmd);
            }
            timing.borrow_mut().dispatched_t = Some(self.now());
            self.confirm_line(format!("{w} (denied: {})", verdict.reason));
            self.finish_timing(&timing);
            let lets_go = cmd.verb == "release" && (key == "mouse" || (key == "all" && self.st.borrow().held_at.is_some()));
            if lets_go {
                self.release_where_pressed(&cmd, &timing, frame).await;
            } else if mouse && cmd.verb == "hold" {
                self.st.borrow_mut().planned_held.remove("mouse");
            }
            self.not_run(&cmd);
            return;
        }
        if self.stopping() {
            self.skip_stopped(&cmd, &timing, Some(held_before));
            return;
        }
        let changes0 = self.s.ring.changes();
        let seq0 = self.s.ring.seq();
        let mut res = if verdict.fast {
            let mut c = cmd.clone();
            c.args.insert("ax_only".into(), json!(true));
            self.execute(&c, frame).await
        } else {
            self.execute(&cmd, frame).await
        };
        if res.error.as_deref() == Some(STOPPED_BEFORE_SEND) {
            self.skip_stopped(&cmd, &timing, Some(held_before));
            return;
        }
        if verdict.fast && res.error.as_deref().is_some_and(|e| e.starts_with(AX_FOCUS_FAILED)) {
            let p = plan.clone().unwrap_or_default();
            let again = self.gate.assess(&cmd, &self.context(), &p.targets, &p.held, false).await;
            verdict = self.finalize(&cmd, again).await;
            set_verdict(&timing, &verdict, false);
            if verdict.action == Action::Deny {
                res = ExecResult::err(format!("denied: {}", verdict.reason));
            } else if self.stopping() {
                self.skip_stopped(&cmd, &timing, Some(held_before));
                return;
            } else {
                res = self.execute(&cmd, frame).await;
                if res.error.as_deref() == Some(STOPPED_BEFORE_SEND) {
                    self.skip_stopped(&cmd, &timing, Some(held_before));
                    return;
                }
            }
        }
        let dispatched = res.posted_t.unwrap_or_else(|| self.now());
        timing.borrow_mut().dispatched_t = Some(dispatched);
        if moves_focus(&cmd) {
            self.note_focus_moved();
        }
        {
            let mut st = self.st.borrow_mut();
            if mouse && res.error.is_none() {
                st.held_at = if cmd.verb == "hold" { hold_at } else { None };
            } else if cmd.verb == "release" && key == "all" && res.error.is_none() {
                st.held_at = None;
            }
            if MUTATING.contains(&cmd.verb.as_str()) {
                st.last_dispatch_t = Some(dispatched);
                st.last_dispatch_client_t = res.posted_client_t;
                if res.error.is_none() {
                    st.last_mutating_cmd = Some(cmd.clone());
                    st.changes_at_mutation = Some(changes0);
                    st.seq_at_mutation = Some(seq0);
                    st.last_posted_client_t = res.posted_client_t;
                }
            }
        }
        let mut status = match &res.error {
            None => "ok".to_string(),
            Some(e) => format!("error: {e}"),
        };
        if verdict.action == Action::Confirm && self.cfg.dry_run {
            status += ", would ask user";
        }
        self.confirm_line(format!("{w} ({status})"));
        if cmd.verb == "note" && res.error.is_none() {
            self.s.tasks.borrow_mut().note_for(note_task_id, cmd.text());
        }
        if cmd.verb == "open" && res.error.is_none() {
            let text = cmd.text();
            self.st.borrow_mut().opened = if has_scheme(text.trim()) { None } else { Some(text.to_string()) };
        }
        if let Some(e) = &res.error {
            timing.borrow_mut().extra.insert("error".into(), json!(e));
            self.not_run(&cmd);
            if draw::is_any_draw_verb(&cmd.verb) {
                self.st.borrow_mut().draw_budget.release(&cmd);
            }
            self.feedback(format!("{w} failed: {e}"));
        }
        self.finish_timing(&timing);
    }

    /// A refused `release mouse` leaves the button down: move back to where it
    /// went down and let go there. Both lines skip the gate.
    async fn release_where_pressed(self: &Rc<Self>, release: &Command, timing: &Timing, frame: &FrameRef) {
        let at = self.st.borrow_mut().held_at.take();
        let Some(at) = at else { return };
        let Some(Parsed::Command(back)) =
            crate::commands::parse_line(&format!("move {} {}", at.0, at.1), Some(frame.width), Some(frame.height), 0, None)
        else {
            return;
        };
        self.st.borrow_mut().pointer_at = Some(at);
        let (turn, index, frame_t) = {
            let t = timing.borrow();
            (t.turn, t.index, t.frame_t)
        };
        for c in [back, release.clone()] {
            let now = self.now();
            let t: Timing = Rc::new(RefCell::new(ActionTiming::new(
                turn,
                index,
                format!("{}  [release where pressed]", c.raw),
                frame_t,
                now,
                now,
                now,
            )));
            let done = Assess::Ready(Verdict::new(Action::Allow, "release where pressed (the release was refused)"));
            Box::pin(self.dispatch(c, t.clone(), frame, Some(done), None)).await;
            let ran = {
                let st = self.st.borrow();
                st.timings.last().is_some_and(|l| Rc::ptr_eq(l, &t))
                    && t.borrow().verdict() == "allow"
                    && t.borrow().error().is_none()
            };
            if !ran {
                return;
            }
        }
    }

    async fn let_go_before_exit(self: &Rc<Self>, why: &str) {
        if self.st.borrow().held_at.is_none() {
            return;
        }
        let Some(frame) = self.s.ring.newest() else { return };
        let Some(Parsed::Command(release)) = crate::commands::parse_line("release mouse", None, None, 0, None) else {
            return;
        };
        let now = self.now();
        let timing: Timing =
            Rc::new(RefCell::new(ActionTiming::new(0, 0, format!("release mouse  [{why}]"), frame.t, now, now, now)));
        self.st.borrow_mut().releasing = true;
        self.release_where_pressed(&release, &timing, &frame).await;
        self.st.borrow_mut().releasing = false;
    }

    async fn let_go_bounded(self: &Rc<Self>, why: &str) {
        let _ = tokio::time::timeout(std::time::Duration::from_secs_f64(LET_GO_TIMEOUT_S), self.let_go_before_exit(why)).await;
        self.st.borrow_mut().releasing = false;
    }

    // -------------------------------------------------------------- execute
    /// WireSink.execute: send one line to the client and wait for its acknowledgement.
    async fn execute(self: &Rc<Self>, cmd: &Command, frame: &FrameRef) -> ExecResult {
        let s = &self.s;
        let mode = s.mode();
        if self.scripted && !s.scripted_ok(&mode) {
            return ExecResult::err("dry_run_only");
        }
        if mode == "guide" && !is_guide_verb(&cmd.verb) {
            return ExecResult::err("guide_mode: Guide never acts");
        }
        if cmd.verb == "say" {
            s.emit("say", json!({"text": cmd.text()}));
        }
        if cmd.verb == "task" {
            s.publish_tasks(None);
        }
        if let Err(e) = s.validate_mode(&mode) {
            return ExecResult::err(e);
        }
        if stale(cmd, frame, s.ring.newest().as_ref(), s.clock.now()) {
            return ExecResult::err("stale_target");
        }
        if cmd.verb == "inspect" {
            s.emit("ink.draw", json!({"shape": "rect", "params": cmd.args, "color": "#4285ff", "ttl_ms": 1200}));
        }
        let cmd_id = s.cmd_id.borrow().clone();
        let mut item = Map::new();
        item.insert("cmd_id".into(), json!(cmd_id));
        item.insert("line".into(), json!(cmd.raw));
        item.insert("seq".into(), json!(frame.seq));
        item.insert("frame_seq".into(), json!(frame.seq));
        item.insert("mode".into(), json!(mode));
        if let Some(p) = target(cmd, frame) {
            item.insert("target".into(), p);
        }
        if cmd.verb == "copy" {
            match crop_png(frame, cmd) {
                Some(img) => {
                    item.insert("image".into(), img);
                }
                None => return ExecResult::err("bad_command: nothing to copy in that region"),
            }
        }
        if is_element_ref_verb(&cmd.verb) {
            let table = cmd.args.get("table").filter(|v| !v.is_null()).cloned();
            let Some(table) = table else { return ExecResult::err("no element table") };
            item.insert("element".into(), json!({"table": table, "n": cmd.args.get("el").cloned().unwrap_or(Value::Null)}));
            if cmd.args.get("ax_only") == Some(&Value::Bool(true)) {
                item.insert("ax_only".into(), json!(true));
            }
        }
        s.label("Working");
        if self.stopping() {
            return ExecResult::err(STOPPED_BEFORE_SEND);
        }
        *s.sent_cmd_id.borrow_mut() = cmd_id.clone();
        let mut data = Map::new();
        data.insert("cmds".into(), json!([item]));
        let reply = s.request(&cmd_id, "computer.commands", 30.0, data).await;
        let ok = reply.as_ref().and_then(|r| r.get("ok")) == Some(&Value::Bool(true));
        if !ok {
            let e = reply
                .as_ref()
                .and_then(|r| r.get("error"))
                .and_then(Value::as_str)
                .filter(|e| !e.is_empty())
                .unwrap_or("no acknowledgement");
            return ExecResult::err(e);
        }
        if cmd.verb == "copy" && mode != "dry-run" && !self.clipboard_said.get() {
            self.clipboard_said.set(true);
            s.emit("say", json!({"text": CLIPBOARD_NOTICE}));
        }
        if cmd.verb == "scroll" {
            s.last_scroll.set(Some((s.clock.now(), cmd.int("dx"), cmd.int("dy"))));
        }
        let at = reply.as_ref().and_then(|r| r.get("at")).and_then(|v| if v.is_boolean() { None } else { v.as_f64() });
        ExecResult { posted_t: Some(s.clock.now()), posted_client_t: at.filter(|a| a.is_finite()), error: None }
    }

    // ------------------------------------------------------------------ turn
    async fn turn(self: &Rc<Self>, turn: usize) -> Result<(usize, bool), String> {
        let s = self.s.clone();
        let frames = s.ring.latest(self.cfg.frames_per_turn);
        let frame = frames.last().cloned().ok_or("no frame")?;
        self.st.borrow_mut().draw_budget.new_turn();
        let table = if self.use_elements {
            s.elements.wait_for(frame.seq as i64, frame.width, frame.height, 0.25).await
        } else {
            None
        };
        self.held_in();
        let request_t = self.now();
        let obs_t = frame.t.max(frame.meta_f64("verified_t").unwrap_or(frame.t));
        {
            let mut st = self.st.borrow_mut();
            st.table = table.clone();
            st.client_stale = false;
            st.planned_held = self.gate.held();
            st.turn = turn;
            for t in &st.timings {
                let mut t = t.borrow_mut();
                let seq = t.extra.get("app_frame_seq").and_then(Value::as_u64).unwrap_or(1 << 30);
                if t.app_response_t.is_some() && t.feedback_t.is_none() && seq <= frame.seq {
                    t.feedback_t = Some(request_t);
                }
            }
            if !st.extra_images.is_empty() {
                let n = frames.len();
                let zooms: Vec<String> =
                    st.extra_images.iter().enumerate().map(|(i, c)| format!("Image {} shows {}", i + n + 1, c.label)).collect();
                let line = format!(
                    "Use image {n} for screen coordinates. Zooms from the previous turn use pixel bounds (left, top, right, bottom). {}.",
                    zooms.join(". ")
                );
                st.feedback.push(line);
            }
        }
        let held_desc = self.held_describe();
        let (context, images) = {
            let mut st = self.st.borrow_mut();
            let tasks = s.tasks.borrow();
            let active = tasks.active();
            let notes = match &active {
                Some(a) if a.status != "done" => tasks.notes(Some(a.id), 10),
                _ => Vec::new(),
            };
            let ctx = Context {
                task: &st.task,
                turn,
                max_turns: self.cfg.max_turns,
                held: held_desc,
                confirmed: &st.confirmed,
                feedback: &st.feedback,
                tasks_summary: tasks.summary(),
                notes,
                transcript: st.transcript.clone(),
                cursor_px: None,
                hints: self.hints.clone(),
                dry_run: self.cfg.dry_run,
                space: &self.space,
                elements: table.as_ref().map(|t| t.lines(&self.space)).unwrap_or_default(),
                elements_truncated: table.as_ref().is_some_and(|t| t.truncated),
                guide: self.cfg.guide,
            };
            let context = build_context(&ctx, &frame);
            drop(tasks);
            st.feedback.clear();
            let mut images: Vec<FrameRef> = frames.clone();
            images.extend(st.extra_images.drain(..).map(|e| e.frame));
            (context, images)
        };
        let prompt = system_prompt(&PromptOptions {
            space: &self.space,
            pointer: false,
            elements: table.is_some(),
            guide: self.cfg.guide,
            platform: &self.cfg.platform,
            language: &self.cfg.language,
            app_client: self.cfg.app_client,
            draw: self.cfg.draw,
            draw_visible: self.cfg.draw_visible,
        });
        let messages = vec![Msg { role: "system", content: prompt }, Msg { role: "user", content: context }];
        let elements = table.as_ref().map(|t| t.to_elements());
        let mut parser = LineParser::new(Some(frame.width), Some(frame.height), &self.space, elements)?;

        // The dispatcher: runs lines in order, after their assessments.
        let (tx, mut rx) = mpsc::unbounded_channel::<(Command, Timing, Assess, Plan)>();
        let watchers: Rc<RefCell<Vec<JoinHandle<()>>>> = Rc::default();
        let me = self.clone();
        let f2 = frame.clone();
        let w2 = watchers.clone();
        let disp = tokio::task::spawn_local(async move {
            while let Some((cmd, timing, assessment, plan)) = rx.recv().await {
                let verb = cmd.verb.clone();
                me.dispatch(cmd, timing.clone(), &f2, Some(assessment), Some(plan)).await;
                if me.stopped() || timing.borrow().extra.contains_key("skipped") {
                    continue;
                }
                let mutating = MUTATING.contains(&verb.as_str());
                if mutating && timing.borrow().verdict() != "deny" {
                    me.st.borrow_mut().turn_mutated = true;
                }
                if !me.cfg.dry_run && mutating {
                    let me2 = me.clone();
                    let t2 = timing.clone();
                    let h = tokio::task::spawn_local(async move { me2.watch_app_response(t2).await });
                    w2.borrow_mut().push(h);
                }
            }
        });
        let provider = self.provider.clone().ok_or("no model")?;
        let mut stream = provider.stream(messages, images, self.cfg.max_tokens);
        let mut headers_t: Option<f64> = None;
        let mut line_start: Option<f64> = None;
        let mut n_cmds = 0usize;
        let mut done_queued = false;
        let children: Rc<RefCell<Vec<tokio::task::AbortHandle>>> = Rc::default();
        children.borrow_mut().push(disp.abort_handle());
        // An aborted job (stop, Esc) drops this future: take its dispatcher,
        // assessments and app-response watchers down with it.
        let _guard = AbortOnDrop(children.clone(), watchers.clone());
        let mut stopped = false;
        let mut failure: Option<String> = None;

        let handle = |parsed: Vec<Parsed>, now: f64, ls: Option<f64>, headers_t: Option<f64>, n_cmds: &mut usize, done_queued: &mut bool| {
            for p in parsed {
                if *done_queued {
                    continue;
                }
                match p {
                    Parsed::Rejected(r) => {
                        self.feedback(format!("rejected {}: {}", crate::util::repr(&r.raw), r.reason));
                    }
                    Parsed::Command(cmd) => {
                        *n_cmds += 1;
                        let mut t = ActionTiming::new(turn, *n_cmds, cmd.raw.clone(), obs_t, request_t, ls.unwrap_or(now), now);
                        t.headers_t = headers_t;
                        let plan = self.plan(&cmd);
                        let a = self.spawn_assess(&cmd, &plan, true);
                        if let Assess::Task(h) = &a {
                            children.borrow_mut().push(h.abort_handle());
                        }
                        if cmd.verb == "done" {
                            *done_queued = true;
                        }
                        let _ = tx.send((cmd, Rc::new(RefCell::new(t)), a, plan));
                    }
                }
            }
        };

        loop {
            let ev = rx_next(&mut stream).await;
            let now = self.now();
            match ev {
                None => {
                    handle(parser.flush(), now, line_start, headers_t, &mut n_cmds, &mut done_queued);
                    break;
                }
                Some(Event::Headers) => {
                    headers_t = Some(now);
                }
                Some(Event::Error(e)) => {
                    failure = Some(e);
                    break;
                }
                Some(Event::Text(chunk)) => {
                    if self.stopped() || self.interrupted.get() {
                        stopped = true;
                        break;
                    }
                    if chunk.is_empty() {
                        continue;
                    }
                    if line_start.is_none() && !chunk.trim().is_empty() {
                        line_start = Some(now);
                    }
                    if chunk.contains('\n') {
                        let parsed = parser.feed(&chunk);
                        handle(parsed, now, line_start, headers_t, &mut n_cmds, &mut done_queued);
                        line_start = if !parser.buffer.trim().is_empty() { Some(now) } else { None };
                    } else {
                        parser.feed(&chunk);
                    }
                }
            }
        }
        drop(stream);
        self.st.borrow_mut().model_s += (self.now() - request_t).max(0.0);
        if let Some(e) = failure {
            for c in children.borrow_mut().drain(..) {
                c.abort();
            }
            for w in watchers.borrow_mut().drain(..) {
                w.abort();
            }
            self.st.borrow_mut().model_failed = true;
            return Err(e);
        }
        drop(tx);
        let _ = disp.await;
        self.st.borrow_mut().watchers.extend(watchers.borrow_mut().drain(..));
        if n_cmds == 0 {
            self.feedback("Your last reply had no valid command lines. Reply with commands only.".into());
        }
        self.report_updates();
        Ok((n_cmds, stopped || self.stopped()))
    }

    fn held_describe(&self) -> String {
        let state = self.s.state.borrow();
        match state.get("held").and_then(Value::as_array) {
            Some(a) if !a.is_empty() => {
                a.iter().map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).collect::<Vec<_>>().join(", ")
            }
            _ => "none".into(),
        }
    }

    async fn watch_app_response(&self, timing: Timing) {
        let Some(d) = timing.borrow().dispatched_t else { return };
        if let Some(f) = self.s.ring.wait_change_after(d, self.cfg.app_response_timeout_s, None).await {
            let mut t = timing.borrow_mut();
            t.app_response_t = Some(f.t);
            t.extra.insert("app_frame_seq".into(), json!(f.seq));
        }
    }

    fn asked(&self) -> bool {
        let st = self.st.borrow();
        st.turn_verbs.contains("say") && st.turn_verbs.iter().all(|v| v == "say" || v == "note" || v == "task")
    }

    fn after_repeat(&self, changes0: u64, result: &mut RunResult) -> bool {
        let moved = self.s.ring.changes() > changes0;
        let mut st = self.st.borrow_mut();
        let acts = st.turn_actions.clone();
        if acts.is_empty() {
            return false;
        }
        if acts == st.prev_actions && !moved {
            st.repeat_streak += 1;
        } else {
            st.repeat_streak = 0;
        }
        st.prev_actions = acts.clone();
        if st.repeat_blocked.len() == acts.len() {
            result.status = "stuck".into();
            let e = format!("skipped a third attempt at the same actions: {}", st.repeat_blocked.join("; "));
            result.error = Some(take(&e, 300).to_string());
            return true;
        }
        if st.repeat_streak == 1 {
            st.feedback.push(format!(
                "You wrote exactly the same actions as last turn: {}. They did not finish the task. Do something different, or say what is blocking you. The same actions again will be skipped.",
                acts.join("; ")
            ));
        }
        false
    }

    fn moved_since_mutation(&self, client_t: Option<f64>) -> bool {
        let st = self.st.borrow();
        let changes = self.s.ring.changes();
        let Some(c0) = st.changes_at_mutation else { return false };
        if changes <= c0 {
            return false;
        }
        let (Some(client_t), Some(seq0)) = (client_t, st.seq_at_mutation) else { return true };
        let new: Vec<FrameRef> = self.s.ring.latest(1 << 16).into_iter().filter(|f| f.changed && f.seq > seq0).collect();
        if (new.len() as u64) < changes - c0 {
            return true;
        }
        new.iter().any(|f| match f.meta.borrow().get("captured") {
            Some(Value::Number(n)) => n.as_f64().is_none_or(|c| c >= client_t),
            _ => true,
        })
    }

    /// Wait (bounded) for the screen to react to the last action. True when a
    /// click or Return since the last settle changed nothing on screen.
    async fn settle(&self) -> bool {
        let mut no_change = false;
        let (last_t, last_client_t, posted) = {
            let st = self.st.borrow();
            (st.last_dispatch_t, st.last_dispatch_client_t, st.last_posted_client_t)
        };
        if !self.cfg.dry_run {
            if let Some(t) = last_t {
                let changed = self.s.ring.wait_change_after(t, self.cfg.app_response_timeout_s, last_client_t).await;
                let moved = self.moved_since_mutation(posted);
                let last = self.st.borrow().last_mutating_cmd.clone();
                if changed.is_none() && !moved {
                    if let Some(cmd) = last {
                        if cmd.verb == "press" && cmd.keys().iter().any(|k| k == "return") {
                            no_change = true;
                            self.feedback(format!(
                                "No visible screen change after {}. In web browsers or background mode, Return may not submit the form: try clicking the Search or Submit button or focusing the field first.",
                                cmd.as_written()
                            ));
                        } else if matches!(cmd.verb.as_str(), "click" | "double" | "el_press") {
                            no_change = true;
                            self.feedback(format!(
                                "No visible screen change after {}. Verify the target position or try a different control.",
                                cmd.as_written()
                            ));
                        }
                    }
                }
                self.st.borrow_mut().last_mutating_cmd = None;
            }
        }
        no_change
    }

    fn app_check(&self) -> Option<String> {
        let opened = self.st.borrow().opened.clone()?;
        if self.cfg.dry_run || self.cfg.background {
            return None;
        }
        let front = self.frontmost_app()?;
        if front.is_empty() || same_app(&opened, &front) {
            return None;
        }
        Some(format!("\"{opened}\" is not in front (the frontmost app is \"{front}\")"))
    }

    async fn verify_done(&self, summary: &str) -> Option<f64> {
        if let Some(why) = self.app_check() {
            self.feedback(format!("You wrote done, but {why}. Check the screen and continue, or say what went wrong."));
            return Some(0.0);
        }
        self.s.ring.newest()?;
        let text = format!("Task: {}\nExpected effect: {summary}", self.st.borrow().task);
        tokio::time::timeout(std::time::Duration::from_secs(8), self.decider.predicate("step_done", &text))
            .await
            .ok()
            .flatten()
    }

    // ------------------------------------------------------------------- run
    pub async fn run(self: &Rc<Self>, task: &str) -> RunResult {
        let result = self.run_inner(task).await;
        self.report_updates();
        result
    }

    async fn run_inner(self: &Rc<Self>, task: &str) -> RunResult {
        self.st.borrow_mut().task = task.to_string();
        let start = self.now();
        {
            let mut tasks = self.s.tasks.borrow_mut();
            if tasks.active().is_none() {
                tasks.add(task, true);
            }
        }
        if self.s.ring.wait_first(5.0).await.is_none() {
            let mut r = RunResult::new("error");
            r.error = Some("no frames captured (Screen Recording permission?)".into());
            return r;
        }
        let mut result = RunResult::new("max_turns");
        let mut turn = 0usize;
        while turn < self.cfg.max_turns {
            if let Some(reason) = self.killswitch.borrow().clone() {
                result.status = "stopped".into();
                result.summary = reason;
                break;
            }
            if self.now() - start > self.cfg.max_seconds {
                result.status = "timeout".into();
                break;
            }
            if self.interrupted.get() {
                self.let_go_before_exit("interrupted").await;
                self.interrupted.set(false);
                self.feedback("The user interrupted; re-check the screen before acting.".into());
            }
            turn += 1;
            {
                let mut st = self.st.borrow_mut();
                st.turn_mutated = false;
                st.inspected = false;
                st.showed = false;
                st.refused_turn = false;
                st.turn_strokes = 0;
                st.stroke_points = 0;
                st.stroke_capped = false;
                st.turn_verbs.clear();
                st.turn_actions.clear();
                st.repeat_blocked.clear();
                st.model_failed = false;
            }
            let changes0 = self.s.ring.changes();
            let (n, _stopped) = match self.turn(turn).await {
                Ok(r) => r,
                Err(e) => {
                    result.status = "error".into();
                    result.error = Some(error_text(&e));
                    if self.st.borrow().model_failed {
                        let name = self.provider.as_ref().map(|p| p.name.clone()).unwrap_or_default();
                        result.failed_model = take(if name.is_empty() { "the model" } else { &name }, 80).to_string();
                    }
                    break;
                }
            };
            result.commands += n;
            if let Some(reason) = self.killswitch.borrow().clone() {
                result.status = "stopped".into();
                result.summary = reason;
                break;
            }
            let (showed, done, inspected) = {
                let st = self.st.borrow();
                (st.showed, st.done_summary.clone(), st.inspected)
            };
            if self.cfg.guide && showed && (done.is_some() || !inspected) {
                result.status = "done".into();
                let said = self.said();
                let tail = said[said.len().saturating_sub(2)..].join(" ");
                result.summary = done.unwrap_or(if tail.is_empty() { "answered".into() } else { tail });
                break;
            }
            if done.is_none() && self.asked() {
                result.status = "asked".into();
                result.summary = self.said().last().cloned().unwrap_or_default();
                break;
            }
            if let Some(summary) = done {
                let acted = self.st.borrow().last_mutating_cmd.is_some();
                if (self.cfg.verify_done || acted) && self.settle().await {
                    self.feedback("You wrote done, but your last action changed nothing on screen, so it did not take effect. If the task was already complete before it, reply with done alone; otherwise try another way.".into());
                    if self.after_repeat(changes0, &mut result) {
                        break;
                    }
                    if turn < self.cfg.max_turns {
                        self.st.borrow_mut().done_summary = None;
                        continue;
                    }
                    result.status = "unverified".into();
                    result.summary = summary;
                    result.error = Some("model said done but its last action changed nothing on screen (no turns left)".into());
                    break;
                }
                let p = if self.cfg.verify_done { self.verify_done(&summary).await } else { None };
                result.verified_p = p;
                if self.cfg.verify_done && !self.cfg.dry_run && p.is_none() {
                    result.status = "unverified".into();
                    result.summary = summary;
                    result.error = Some("model said done but step_done returned no verdict".into());
                    break;
                }
                if let Some(p) = p.filter(|p| *p < self.cfg.done_threshold) {
                    if !self.cfg.dry_run && self.after_repeat(changes0, &mut result) {
                        break;
                    }
                    if !self.cfg.dry_run && turn < self.cfg.max_turns {
                        self.feedback(format!("Verifier thinks the task is not done yet (p={p:.2}). Check the screen and continue."));
                        self.st.borrow_mut().done_summary = None;
                        continue;
                    }
                    let why = if self.cfg.dry_run { "dry-run: the screen never changes" } else { "no turns left" };
                    result.status = "unverified".into();
                    result.summary = summary;
                    result.error = Some(format!(
                        "model said done but step_done p={p:.2} < {} (the latest screenshot does not show the claimed effect; {why})",
                        py_float(self.cfg.done_threshold)
                    ));
                    break;
                }
                result.status = "done".into();
                result.summary = summary;
                break;
            }
            self.settle().await;
            if self.after_repeat(changes0, &mut result) {
                break;
            }
        }
        result.turns = turn;
        for w in self.st.borrow_mut().watchers.drain(..) {
            w.abort();
        }
        self.let_go_before_exit(&format!("run ended: {}", result.status)).await;
        result
    }

    /// Direct commands (MCP act, instant commands): each line gated and sent in order.
    pub async fn raw(self: &Rc<Self>, lines: &[String]) -> Result<Vec<String>, String> {
        let frame = self.s.ring.newest();
        let Some(frame) = frame.filter(|_| !lines.is_empty()) else {
            return Err("need a frame and at least one command".into());
        };
        let table = if self.use_elements { self.s.elements.for_frame(frame.width, frame.height) } else { None };
        let elements = table.as_ref().map(|t| t.to_elements());
        self.st.borrow_mut().table = table.clone();
        let mut commands = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            match crate::commands::parse_line(line, Some(frame.width), Some(frame.height), i, elements.as_ref()) {
                Some(Parsed::Command(c)) if !line.contains('\n') && !line.contains('\r') => commands.push(c),
                _ => return Err("invalid command batch".into()),
            }
        }
        {
            let mut st = self.st.borrow_mut();
            st.task = "Direct commands".into();
            st.turn = 1;
        }
        self.held_in();
        self.st.borrow_mut().planned_held = self.gate.held();
        for (i, cmd) in commands.into_iter().enumerate() {
            let t = self.now();
            let timing: Timing =
                Rc::new(RefCell::new(ActionTiming::new(1, i + 1, cmd.raw.clone(), frame.t, t, t, t)));
            self.dispatch(cmd, timing, &frame, None, None).await;
            let (deny, soft) = {
                let st = self.st.borrow();
                match st.timings.last() {
                    Some(l) => {
                        let l = l.borrow();
                        (l.verdict() == "deny", l.extra.contains_key("soft"))
                    }
                    None => (false, false),
                }
            };
            if self.interrupted.get() || (deny && !soft) {
                break;
            }
        }
        self.let_go_bounded("direct commands ended").await;
        Ok(self.confirmed())
    }

    pub fn timing_errors(&self) -> Vec<(String, String)> {
        self.timings()
            .iter()
            .map(|t| {
                let t = t.borrow();
                (t.error().unwrap_or("").to_string(), t.verdict().to_string())
            })
            .collect()
    }
}

fn action_name(a: Action) -> &'static str {
    match a {
        Action::Allow => "allow",
        Action::Confirm => "confirm",
        Action::Deny => "deny",
    }
}

fn set_verdict(timing: &Timing, v: &Verdict, full: bool) {
    let mut t = timing.borrow_mut();
    t.extra.insert("verdict".into(), json!(action_name(v.action)));
    if v.fast {
        t.extra.insert("risk_backend".into(), json!(v.backend));
    }
    if let Some(r) = v.risk {
        t.extra.insert("risk".into(), json!((r * 1000.0).round() / 1000.0));
        if full {
            t.extra.insert("risk_ms".into(), json!((v.decision_ms.unwrap_or(0.0) * 10.0).round() / 10.0));
        }
        t.extra.insert("risk_backend".into(), json!(v.backend));
    } else if !full {
        t.extra.insert("risk_backend".into(), json!(v.backend));
    }
}

/// Python's str(float) for thresholds like 0.5.
pub fn py_float(v: f64) -> String {
    if v.fract() == 0.0 { format!("{v:.1}") } else { format!("{v}") }
}

pub fn error_text(e: &str) -> String {
    take(&crate::util::squash(e), 300).to_string()
}

fn cmd_serial(v: Option<&Value>) -> i64 {
    let Some(s) = v.and_then(Value::as_str) else { return 0 };
    s.strip_prefix("c_").and_then(|d| if d.len() == 12 && d.bytes().all(|b| b.is_ascii_digit()) { d.parse().ok() } else { None }).unwrap_or(0)
}

fn clean_text(s: &str) -> String {
    let t: String = s.chars().filter(|c| !c.is_control()).collect();
    take(&crate::util::squash(&t), 200).to_string()
}

async fn rx_next(rx: &mut mpsc::UnboundedReceiver<Event>) -> Option<Event> {
    rx.recv().await
}

/// Aborts a turn's child tasks when the turn's future is dropped.
struct AbortOnDrop(Rc<RefCell<Vec<tokio::task::AbortHandle>>>, Rc<RefCell<Vec<JoinHandle<()>>>>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for c in self.0.borrow_mut().drain(..) {
            c.abort();
        }
        for w in self.1.borrow_mut().drain(..) {
            w.abort();
        }
    }
}

// ----------------------------------------------------------- dispatch helpers

/// Where a line acts, for the overlay and the client: {x, y, display}.
pub fn target(cmd: &Command, frame: &Frame) -> Option<Value> {
    let display = frame.meta.borrow().get("display").and_then(Value::as_i64).unwrap_or(0);
    if is_element_ref_verb(&cmd.verb) {
        let el = cmd.args.get("element")?;
        let g = |k: &str| el.get(k).and_then(Value::as_i64).unwrap_or(0);
        return Some(json!({"x": g("x") + g("w").div_euclid(2), "y": g("y") + g("h").div_euclid(2), "display": display}));
    }
    if is_coord_verb(&cmd.verb) {
        let a = &cmd.args;
        let x = a.get("x").or_else(|| a.get("x1"))?.as_i64()?;
        let y = a.get("y").or_else(|| a.get("y1"))?.as_i64()?;
        return Some(json!({"x": x, "y": y, "display": display}));
    }
    None
}

fn crop_png(frame: &Frame, cmd: &Command) -> Option<Value> {
    let (x, y, w, h) = (cmd.int("x"), cmd.int("y"), cmd.int("w"), cmd.int("h"));
    let (l, t) = (x.max(0), y.max(0));
    let (r, b) = ((x + w).min(frame.width), (y + h).min(frame.height));
    if r - l < 2 || b - t < 2 {
        return None;
    }
    let img = image::load_from_memory(&frame.jpeg).ok()?;
    let crop = img.crop_imm(l as u32, t as u32, (r - l) as u32, (b - t) as u32).to_rgb8();
    let mut buf = std::io::Cursor::new(Vec::new());
    crop.write_to(&mut buf, image::ImageFormat::Png).ok()?;
    use base64::Engine;
    let png = base64::engine::general_purpose::STANDARD.encode(buf.into_inner());
    Some(json!({"png": png, "width": r - l, "height": b - t}))
}

/// The screen changed under a coordinate line since its frame: do not send it.
pub fn stale(cmd: &Command, frame: &FrameRef, latest: Option<&FrameRef>, now: f64) -> bool {
    if is_element_ref_verb(&cmd.verb) {
        return false;
    }
    let Some(p) = target(cmd, frame) else { return false };
    let Some(latest) = latest else { return false };
    if Rc::ptr_eq(latest, frame) || now - frame.t <= 1.5 {
        return false;
    }
    let disp = |f: &Frame| f.meta.borrow().get("display").cloned();
    if (frame.width, frame.height, disp(frame)) != (latest.width, latest.height, disp(latest)) {
        return true;
    }
    if latest.jpeg == frame.jpeg {
        return false;
    }
    let (x, y) = (p["x"].as_i64().unwrap_or(0), p["y"].as_i64().unwrap_or(0));
    let (x2, y2) = if cmd.verb == "drag" { (cmd.int("x2"), cmd.int("y2")) } else { (x, y) };
    let bx = (x.min(x2) - 8, y.min(y2) - 8, x.max(x2) + 9, y.max(y2) + 9);
    let pixels = |f: &Frame| -> Option<Vec<u8>> {
        let img = image::load_from_memory(&f.jpeg).ok()?.to_rgb8();
        let mut out = Vec::new();
        for yy in bx.1..bx.3 {
            for xx in bx.0..bx.2 {
                if xx < 0 || yy < 0 || xx >= img.width() as i64 || yy >= img.height() as i64 {
                    out.extend([0, 0, 0]);
                } else {
                    out.extend(img.get_pixel(xx as u32, yy as u32).0);
                }
            }
        }
        Some(out)
    };
    pixels(frame) != pixels(latest)
}
