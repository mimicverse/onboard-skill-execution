// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Task API v1 bindings shared by TaskExecutor and its local consumers.

pub mod choice;
#[cfg(unix)]
pub mod client;
pub mod identity;
pub mod task;
pub mod value;
pub mod wire;
