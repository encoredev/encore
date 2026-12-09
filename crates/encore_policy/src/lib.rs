//! Policies: rules about which services may use which infrastructure, and
//! how an app's parts may depend on each other, written in CEL over the
//! policy model (`encore.policy.v1`).
//!
//! This crate reads policies as an app declares them and checks them against
//! the model, so that a policy that could never work is reported where it is
//! written, when the app is parsed. Evaluating them comes later.

pub mod check;
pub mod declare;
pub mod eval;
pub mod schema;
pub mod template;

pub use declare::{Effect, Policy, Problem, read_policies, written_range};
pub use schema::Subject;
