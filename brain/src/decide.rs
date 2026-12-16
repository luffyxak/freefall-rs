//! Deciders: small yes/no and score questions (risk, step_done). Port of
//! decide/fake.py and decide/local.py. Remote deciders are not ported: the
//! local keyword decider stands in for them (see README).
use std::time::Duration;

use serde_json::{Map, Value};

use crate::text::{imperative, risk_level};

#[derive(Debug, Clone)]
pub enum Decider {
    /// Scripted answers for tests and benchmarks (FREEFALL_FAKE_ANSWERS, FREEFALL_FAKE_DECIDE_MS).
    Fake { answers: Map<String, Value>, delay: Duration },
    /// Keyword heuristics, offline.
    Local,
}

impl Decider {
    pub fn from_spec(spec: &str) -> Decider {
        if spec.split(':').next() == Some("fake") {
            let answers = std::env::var("FREEFALL_FAKE_ANSWERS")
                .ok()
                .filter(|s| !s.is_empty())
                .and_then(|s| serde_json::from_str::<Map<String, Value>>(&s).ok())
                .unwrap_or_default();
            let ms: f64 =
                std::env::var("FREEFALL_FAKE_DECIDE_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(0.0);
            Decider::Fake { answers, delay: Duration::from_secs_f64(ms.max(0.0) / 1000.0) }
        } else {
            Decider::Local
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Decider::Fake { .. } => "fake",
            Decider::Local => "local",
        }
    }

    async fn wait(&self) {
        if let Decider::Fake { delay, .. } = self {
            if !delay.is_zero() {
                tokio::time::sleep(*delay).await;
            }
        }
    }

    /// A `score` question (risk): the raw score on 0..levels-1, or None when unusable.
    pub async fn score(&self, name: &str, text: &str, levels: i64) -> Option<f64> {
        self.wait().await;
        match self {
            Decider::Fake { answers, .. } => match answers.get(name) {
                None => Some(0.0),
                Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())),
            },
            Decider::Local => Some(risk_level(text, levels)),
        }
    }

    /// A `predicate` question: probability of yes.
    pub async fn predicate(&self, name: &str, text: &str) -> Option<f64> {
        self.wait().await;
        match self {
            Decider::Fake { answers, .. } => match answers.get(name) {
                None => Some(0.5),
                Some(v) => v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())),
            },
            Decider::Local => Some(match name {
                "addressed_to_agent" => {
                    if imperative(text) {
                        0.85
                    } else {
                        0.3
                    }
                }
                "needs_replan" => 0.1,
                _ => 0.5,
            }),
        }
    }
}

/// The score on 0..1, or None when it is out of 0..levels-1 or not finite (never clamped).
pub fn normalized_score(score: Option<f64>, levels: i64) -> Option<f64> {
    let s = score?;
    if !s.is_finite() {
        return None;
    }
    let top = if levels > 1 { (levels - 1) as f64 } else { 1.0 };
    if !(0.0..=top).contains(&s) {
        return None;
    }
    Some(s / top)
}
