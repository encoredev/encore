//! Smoke tests: a built `encore`, run as a developer runs it, against the
//! fixture apps under `tests/`.
//!
//! The `encore` tested is the one `ENCORE_SMOKE_BIN` names: a distribution's
//! `bin/encore`, or `target/debug/encore`, relative to the repository root
//! unless absolute. Unset, every test is skipped, saying so.
//!
//! ```sh
//! ENCORE_SMOKE_BIN=target/debug/encore cargo test -p encore-smoke-tests
//! ```
//!
//! Each test gets a copy of its fixture and a daemon of its own, in a home
//! directory of its own, so it neither uses nor disturbs the developer's
//! daemon and apps, nor another test's (see [`util::setup`]).
//!
//! A test is declared with [`smoketest!`], after ripgrep's `rgtest!`, and
//! holds the CLI to expected outputs with [`expect_test`]: files beside the
//! specs they belong to (`expect_file!`), or literals in the test
//! (`expect![[...]]`). `UPDATE_EXPECT=1` writes what each test got instead.

pub use expect_test;

pub mod expect;
mod macros;
pub mod util;
