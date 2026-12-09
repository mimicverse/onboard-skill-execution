// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Versioned contracts for Onboard clients and skill authors.

#[cfg(unix)]
pub mod client;
pub mod execution;
pub mod library;
pub mod motion;
pub mod skill;
pub use onboard_task_api::{identity, task};
pub mod wire;
