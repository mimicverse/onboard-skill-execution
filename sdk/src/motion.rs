// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Local finite-motion provider protocol. Use the usual length-prefixed frames.

use prost::{Message, Oneof};

use crate::identity::Binding;
use crate::library::WalkPlan;
use crate::skill::{TerminalPosture, WalkMotion};

pub const VERSION: u32 = 1;

/// Assembly-qualified source identity and measurement coordinates.
#[derive(Clone, PartialEq, Message)]
pub struct MotionBasis {
    #[prost(string, tag = "1")]
    pub machine: String,
    #[prost(string, tag = "2")]
    pub reference_frame: String,
    #[prost(string, tag = "3")]
    pub reference_point: String,
    #[prost(string, tag = "4")]
    pub calibration_version: String,
    #[prost(bytes = "vec", tag = "5")]
    pub calibration_sha256: Vec<u8>,
}

/// The execution and original board-clock grid whose measurements are requested.
#[derive(Clone, PartialEq, Message)]
pub struct MotionWindowId {
    #[prost(string, tag = "1")]
    pub run_binding: String,
    #[prost(message, optional, tag = "2")]
    pub binding: Option<Binding>,
    #[prost(uint64, tag = "3")]
    pub execution_id: u64,
    #[prost(uint64, tag = "4")]
    pub revision: u64,
    #[prost(uint64, tag = "5")]
    pub grant: u64,
    #[prost(uint64, tag = "6")]
    pub device_generation: u64,
    #[prost(uint64, tag = "7")]
    pub first_slot_request: u64,
    #[prost(string, tag = "8")]
    pub clock_epoch: String,
    #[prost(uint64, tag = "9")]
    pub started_at_ns: u64,
    #[prost(uint64, tag = "10")]
    pub period_ns: u64,
    #[prost(uint32, tag = "11")]
    pub slots: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MotionRequest {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(message, optional, tag = "2")]
    pub window: Option<MotionWindowId>,
    #[prost(oneof = "MotionMeasurement", tags = "3, 5")]
    pub measurement: Option<MotionMeasurement>,
    #[prost(uint64, tag = "4")]
    pub deadline_ms: u64,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum MotionMeasurement {
    #[prost(message, tag = "3")]
    Walk(WalkPlan),
    #[prost(message, tag = "5")]
    TerminalPosture(TerminalPostureRequest),
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct TerminalPostureRequest {}

/// The provider reports identity and basis from its capture. Absent evidence
/// denotes an unavailable measurement for this window.
#[derive(Clone, PartialEq, Message)]
pub struct MotionReply {
    #[prost(uint32, tag = "1")]
    pub version: u32,
    #[prost(message, optional, tag = "2")]
    pub window: Option<MotionWindowId>,
    #[prost(message, optional, tag = "3")]
    pub basis: Option<MotionBasis>,
    #[prost(oneof = "MotionEvidence", tags = "4, 5")]
    pub evidence: Option<MotionEvidence>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum MotionEvidence {
    #[prost(message, tag = "4")]
    Walk(WalkMotion),
    #[prost(message, tag = "5")]
    TerminalPosture(TerminalPosture),
}
