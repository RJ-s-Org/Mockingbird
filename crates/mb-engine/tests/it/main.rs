//! The integration tests of mb-engine, in one binary: one module per former
//! `tests/<name>.rs`, so test paths read `<name>::<test>`.
//!
//! No module changes process-global state (environment variables, the
//! current directory, a global tracing subscriber or metrics recorder), so
//! they share one process safely under `cargo test`.
// `cfg(test)` marks the helpers as test code for clippy (`allow-expect-in-tests`).
#![cfg(test)]

mod budget;
mod choice_member;
mod contract_values;
mod debug;
mod error_quality;
mod faker;
mod faker_validity;
mod fill;
mod generate;
mod guards;
mod media_examples;
mod message;
mod perf;
mod pii;
mod prompt_size;
mod repetition;
mod salvage;
mod scenario;
mod seed;
mod state_refusals;
mod stream;
mod success_enum;
mod support;
