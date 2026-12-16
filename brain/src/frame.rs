//! Frames, the frame ring and the session clock (capture/ring.py, clock.py, types.py).
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Seconds since session start on the monotonic clock.
#[derive(Debug, Clone, Copy)]
pub struct SessionClock {
    t0: Instant,
}

impl Default for SessionClock {
    fn default() -> Self {
        Self { t0: Instant::now() }
    }
}

impl SessionClock {
    pub fn now(&self) -> f64 {
        self.t0.elapsed().as_secs_f64()
    }
}

#[derive(Debug)]
pub struct Frame {
    pub jpeg: Rc<Vec<u8>>,
    pub width: i64,
    pub height: i64,
    /// Session time the frame reached the brain.
    pub t: f64,
    pub seq: u64,
    pub changed: bool,
    pub meta: RefCell<Map<String, Value>>,
}

impl Frame {
    pub fn meta_f64(&self, key: &str) -> Option<f64> {
        match self.meta.borrow().get(key) {
            Some(Value::Number(n)) => n.as_f64(),
            _ => None,
        }
    }
}

pub type FrameRef = Rc<Frame>;

#[derive(Default)]
struct RingInner {
    frames: VecDeque<FrameRef>,
    seq: u64,
    changes: u64,
}

pub struct FrameRing {
    size: usize,
    inner: RefCell<RingInner>,
    notify: Notify,
}

impl FrameRing {
    pub fn new(size: usize) -> Self {
        Self { size: size.max(1), inner: RefCell::default(), notify: Notify::new() }
    }

    pub fn push(&self, mut frame: Frame, seq: u64) -> FrameRef {
        let f = {
            let mut r = self.inner.borrow_mut();
            r.seq = seq;
            frame.seq = seq;
            if frame.changed {
                r.changes += 1;
            }
            let f = Rc::new(frame);
            if r.frames.len() == self.size {
                r.frames.pop_front();
            }
            r.frames.push_back(f.clone());
            f
        };
        self.notify.notify_waiters();
        f
    }

    pub fn notify(&self) {
        self.notify.notify_waiters();
    }

    pub fn latest(&self, n: usize) -> Vec<FrameRef> {
        let r = self.inner.borrow();
        let skip = r.frames.len().saturating_sub(n);
        r.frames.iter().skip(skip).cloned().collect()
    }

    pub fn newest(&self) -> Option<FrameRef> {
        self.inner.borrow().frames.back().cloned()
    }

    pub fn seq(&self) -> u64 {
        self.inner.borrow().seq
    }

    pub fn changes(&self) -> u64 {
        self.inner.borrow().changes
    }

    fn find(&self, pred: &dyn Fn(&Frame) -> bool) -> Option<FrameRef> {
        self.inner.borrow().frames.iter().find(|f| pred(f)).cloned()
    }

    /// The first kept frame matching `pred`, waiting up to `timeout` seconds.
    pub async fn wait_for(&self, pred: impl Fn(&Frame) -> bool, timeout: f64) -> Option<FrameRef> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(timeout.max(0.0));
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(f) = self.find(&pred) {
                return Some(f);
            }
            if tokio::time::Instant::now() >= deadline {
                return None;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.find(&pred);
            }
        }
    }

    pub async fn wait_first(&self, timeout: f64) -> Option<FrameRef> {
        self.wait_for(|_| true, timeout).await
    }

    pub async fn wait_change_after(&self, t: f64, timeout: f64, client_t: Option<f64>) -> Option<FrameRef> {
        self.wait_for(|f| f.changed && shows_after(f, t, client_t), timeout).await
    }
}

pub fn shows_after(f: &Frame, t: f64, client_t: Option<f64>) -> bool {
    if let (Some(ct), Some(cap)) = (client_t, f.meta_f64("captured")) {
        return cap > ct;
    }
    f.t > t
}

/// Per-line clocks (types.ActionTiming), reported to the client as clock.report.
#[derive(Debug, Clone, Default)]
pub struct ActionTiming {
    pub turn: usize,
    pub index: usize,
    pub command: String,
    pub frame_t: f64,
    pub request_t: f64,
    pub headers_t: Option<f64>,
    pub line_start_t: f64,
    pub line_done_t: f64,
    pub dispatched_t: Option<f64>,
    pub app_response_t: Option<f64>,
    pub feedback_t: Option<f64>,
    pub extra: Map<String, Value>,
}

fn ms(a: Option<f64>, b: Option<f64>) -> Value {
    match (a, b) {
        (Some(a), Some(b)) => {
            let v = ((b - a) * 1000.0 * 10.0).round() / 10.0;
            serde_json::Number::from_f64(v).map(Value::Number).unwrap_or(Value::Null)
        }
        _ => Value::Null,
    }
}

impl ActionTiming {
    pub fn new(turn: usize, index: usize, command: impl Into<String>, frame_t: f64, request_t: f64, start: f64, done: f64) -> Self {
        Self { turn, index, command: command.into(), frame_t, request_t, headers_t: Some(request_t), line_start_t: start, line_done_t: done, ..Default::default() }
    }
    pub fn verdict(&self) -> &str {
        self.extra.get("verdict").and_then(Value::as_str).unwrap_or("")
    }
    pub fn error(&self) -> Option<&str> {
        self.extra.get("error").and_then(Value::as_str)
    }
    /// observation, transport, inference, line, dispatch, app_response, feedback (ms).
    pub fn clocks(&self) -> [Value; 7] {
        [
            ms(Some(self.frame_t), Some(self.request_t)),
            ms(Some(self.request_t), self.headers_t),
            ms(self.headers_t.or(Some(self.request_t)), Some(self.line_start_t)),
            ms(Some(self.line_start_t), Some(self.line_done_t)),
            ms(Some(self.line_done_t), self.dispatched_t),
            ms(self.dispatched_t, self.app_response_t),
            ms(self.app_response_t, self.feedback_t),
        ]
    }
}
