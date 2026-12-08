// SPDX-License-Identifier: Apache-2.0

//! Core of Lumen: config, local HTTP, ACP harnesses, server stats, and the
//! COSMIC window (behind the `gui` feature).

pub mod config;
pub mod control;
pub mod events;
pub mod harness;
pub mod history;
pub mod http_client;
pub mod launch;
pub mod models;
pub mod openai;
pub mod redact;
pub mod server;
pub mod session;

#[cfg(feature = "gui")]
mod ui;

#[cfg(feature = "gui")]
pub use ui::run;
