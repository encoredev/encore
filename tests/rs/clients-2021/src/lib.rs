//! Compiles the service clients Encore generates on edition 2021: those of
//! `tests/rs/clients`, which is on 2024.

#![deny(warnings, clippy::all, clippy::pedantic)]

#[path = "../../clients/src/calls.rs"]
pub mod calls;
#[path = "../../clients/src/encore_gen/mod.rs"]
pub mod encore_gen;
