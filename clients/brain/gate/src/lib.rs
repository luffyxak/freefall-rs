//! Freefall's safety gate in Rust (Rust brain phase 1).
//!
//! This crate holds the parts of `freefall/safety/gate.py` that are pure
//! rules: the hard deny rules on typed text, the always-confirm key
//! combinations, and which commands get a risk check. The Python gate stays
//! the reference: `tests/parity.rs` runs every input the Python test suite
//! fed the gate (plus sweeps of key combinations and code points) and
//! requires the same verdict and reason. Regenerate the fixture with
//! `make parity-fixtures` (dev repo) after any change to the Python gate.

pub mod deny;
pub mod pattern;
#[rustfmt::skip]
pub mod pyclass;
pub mod rules;

pub use deny::{deny_text, normalize_for_deny, windows_deny_text};
pub use rules::{Action, Command, Platform, Rules, Verdict};
