//! Go syntax support for Encore.
//!
//! The crate is intentionally shaped after Go's `go/token`, `go/scanner`,
//! `go/ast`, and `go/parser` packages. The tokenizer, position machinery, and
//! recursive-descent parser are all implemented in pure Rust. The parser
//! exposes a canonical AST representation that mirrors the official Go AST,
//! reproducing Go 1.25's parser behavior exactly and serializing to the same
//! JSON shape the `go/ast` reflection encoding produces.

pub mod ast;
pub mod constraint;
pub mod flat;
pub mod goast;
mod goparser;
pub mod parser;
pub mod scanner;
pub mod strconv;
pub mod token;
pub mod visit;
