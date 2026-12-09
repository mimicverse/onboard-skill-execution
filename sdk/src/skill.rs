// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Skill programs and effect checkers consume the same immutable evidence.

use prost::{Enumeration, Message};

use crate::identity::TypeRef;
pub use onboard_task_api::value::{EvidenceRef, Observation, Scalar, Value, WalkTarget};

pub const WASM_LOAD_ABI: &str = "onboard.skill.wasm.v1";
pub const WASM_TARGET_ABI: &str = "wasm32-unknown-unknown";

#[derive(Clone, PartialEq, Message)]
pub struct ProgramInput {
    #[prost(message, optional, tag = "1")]
    pub target: Option<Value>,
    #[prost(message, optional, tag = "2")]
    pub observation: Option<Observation>,
    #[prost(message, optional, tag = "3")]
    pub choice: Option<crate::library::ChoiceContract>,
    #[prost(uint64, optional, tag = "4")]
    pub answered_event_id: Option<u64>,
    #[prost(message, optional, tag = "5")]
    pub walk_motion: Option<WalkMotion>,
    #[prost(message, optional, tag = "6")]
    pub terminal_posture: Option<TerminalPosture>,
}

/// Measured posture from the original grid's final adopted slot.
#[derive(Clone, PartialEq, Message)]
pub struct TerminalPosture {
    #[prost(message, optional, tag = "1")]
    pub reference: Option<EvidenceRef>,
    #[prost(uint64, tag = "2")]
    pub sampled_at_ns: u64,
    #[prost(uint64, tag = "3")]
    pub physics_step: u64,
    /// Height in meters relative to the configured ground reference.
    #[prost(double, optional, tag = "4")]
    pub body_height_m: Option<f64>,
    /// Three components of unit gravity in the configured body frame.
    #[prost(double, repeated, tag = "5")]
    pub projected_gravity: Vec<f64>,
}

/// An aligned board-clock motion window from the configured provider.
#[derive(Clone, PartialEq, Message)]
pub struct WalkMotion {
    #[prost(message, optional, tag = "1")]
    pub reference: Option<EvidenceRef>,
    /// Forward-phase endpoints, followed by the stop samples after settling.
    #[prost(message, repeated, tag = "2")]
    pub samples: Vec<WalkMotionSample>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WalkMotionSample {
    #[prost(uint64, tag = "1")]
    pub sampled_at_ns: u64,
    /// Signed position along the activation's initial body heading.
    #[prost(double, tag = "2")]
    pub forward_position_mm: f64,
    /// Planar velocity magnitude for the configured body reference point.
    #[prost(double, tag = "3")]
    pub planar_speed_mm_per_s: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct ProgramResult {
    #[prost(enumeration = "ProgramDisposition", tag = "1")]
    pub disposition: i32,
    #[prost(message, repeated, tag = "2")]
    pub facts: Vec<Fact>,
    #[prost(string, tag = "3")]
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ProgramDisposition {
    Unspecified = 0,
    Completed = 1,
    Unknown = 2,
    AwaitingEvidence = 3,
    AwaitingChoice = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct Fact {
    #[prost(string, tag = "1")]
    pub slot: String,
    #[prost(message, optional, tag = "2")]
    pub value_type: Option<TypeRef>,
    #[prost(message, optional, tag = "3")]
    pub value: Option<Value>,
    #[prost(message, repeated, tag = "4")]
    pub evidence: Vec<EvidenceRef>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EffectInput {
    #[prost(message, optional, tag = "1")]
    pub contract: Option<crate::library::SkillContract>,
    #[prost(message, optional, tag = "2")]
    pub input: Option<ProgramInput>,
    #[prost(message, optional, tag = "3")]
    pub program: Option<ProgramResult>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EffectResult {
    #[prost(message, repeated, tag = "1")]
    pub verdicts: Vec<EffectVerdict>,
}

#[derive(Clone, PartialEq, Message)]
pub struct EffectVerdict {
    #[prost(string, tag = "1")]
    pub slot: String,
    #[prost(enumeration = "EffectStatus", tag = "2")]
    pub status: i32,
    #[prost(string, tag = "3")]
    pub reason: String,
    #[prost(message, repeated, tag = "4")]
    pub evidence: Vec<EvidenceRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum EffectStatus {
    Unspecified = 0,
    Established = 1,
    Refuted = 2,
    Unknown = 3,
    AwaitingEvidence = 4,
}

/// A guest's disposition after receiving synchronized input. Waiting for an
/// observation is owned by the Runtime and is visible through execution queries.
pub enum ProgramOutput {
    Completed(Vec<Fact>),
    Unknown { facts: Vec<Fact>, reason: String },
    AwaitingChoice { reason: String },
}

impl From<ProgramOutput> for ProgramResult {
    fn from(output: ProgramOutput) -> Self {
        let (disposition, facts, reason) = match output {
            ProgramOutput::Completed(facts) => {
                (ProgramDisposition::Completed, facts, String::new())
            }
            ProgramOutput::Unknown { facts, reason } => {
                (ProgramDisposition::Unknown, facts, reason)
            }
            ProgramOutput::AwaitingChoice { reason } => {
                (ProgramDisposition::AwaitingChoice, Vec::new(), reason)
            }
        };
        Self {
            disposition: disposition as i32,
            facts,
            reason,
        }
    }
}

/// A verdict the effect checker can produce for synchronized evidence.
#[derive(Clone, Copy)]
#[repr(i32)]
pub enum CheckedEffect {
    Established = EffectStatus::Established as i32,
    Refuted = EffectStatus::Refuted as i32,
    Unknown = EffectStatus::Unknown as i32,
}

pub struct CheckedVerdict {
    pub slot: String,
    pub status: CheckedEffect,
    pub reason: String,
    pub evidence: Vec<EvidenceRef>,
}

impl From<Vec<CheckedVerdict>> for EffectResult {
    fn from(verdicts: Vec<CheckedVerdict>) -> Self {
        Self {
            verdicts: verdicts
                .into_iter()
                .map(|verdict| EffectVerdict {
                    slot: verdict.slot,
                    status: verdict.status as i32,
                    reason: verdict.reason,
                    evidence: verdict.evidence,
                })
                .collect(),
        }
    }
}

/// Reads an immutable snapshot and produces the contract's typed result slots.
pub trait SkillProgram {
    fn run(input: ProgramInput) -> ProgramOutput;
}

/// Evaluates whether the fixed result and evidence establish the skill's effects.
pub trait EffectChecker {
    fn check(input: EffectInput) -> Vec<CheckedVerdict>;
}

/// Exports the two entry points of the first read-only Wasm load ABI.
#[macro_export]
macro_rules! export_read_only_skill {
    ($program:ty, $checker:ty) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn skill_run() -> i32 {
            $crate::skill::guest::invoke(|input| {
                $crate::skill::ProgramResult::from(<$program as $crate::skill::SkillProgram>::run(
                    input,
                ))
            })
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn effect_check() -> i32 {
            $crate::skill::guest::invoke(|input| {
                $crate::skill::EffectResult::from(
                    <$checker as $crate::skill::EffectChecker>::check(input),
                )
            })
        }
    };
}

#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub mod guest {
    use prost::Message;

    #[link(wasm_import_module = "onboard_skill_v1")]
    unsafe extern "C" {
        fn input_size() -> i32;
        fn read_input(destination: *mut u8, length: i32) -> i32;
        fn write_output(source: *const u8, length: i32) -> i32;
    }

    pub fn invoke<I: Message + Default, O: Message>(call: impl FnOnce(I) -> O) -> i32 {
        // SAFETY: `input_size` is a pure host query that inspects no guest pointers.
        let length = unsafe { input_size() };
        let Ok(size) = usize::try_from(length) else {
            return -1;
        };
        let mut input = vec![0; size];
        // SAFETY: `input` is uniquely owned and has `size == length` writable bytes for the call.
        if unsafe { read_input(input.as_mut_ptr(), length) } != 0 {
            return -1;
        }
        let Ok(input) = I::decode(input.as_slice()) else {
            return -1;
        };
        let output = call(input).encode_to_vec();
        let Ok(length) = i32::try_from(output.len()) else {
            return -1;
        };
        // SAFETY: `output` remains live and immutable with `length` readable bytes for the call.
        unsafe { write_output(output.as_ptr(), length) }
    }
}
