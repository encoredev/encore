//! Compiles the service clients Encore generates, as a service's crate does,
//! with only `encore-dev`, and under the strictest lints a crate could set:
//! the generated code turns them off for itself. `encore_gen` is checked in,
//! and kept current by `encore_clientgen`'s `rust_fixture` test; `tests/calls.rs`
//! calls a mock of the service with it.

#![deny(warnings, clippy::all, clippy::pedantic)]

pub mod calls;
pub mod encore_gen;
