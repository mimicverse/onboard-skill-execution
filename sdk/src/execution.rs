// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::{Enumeration, Message, Oneof};

use crate::identity::{AdmissionWindow, Binding, ReleaseRef, RequestId};
use crate::library::VerifiedEntry;
use crate::skill::{EffectResult, EvidenceRef, Observation, ProgramResult, Value};
pub use onboard_task_api::choice::{ChoiceEvent, ExecutionUpdate, RevisionReceipt};

#[derive(Clone, PartialEq, Message)]
pub struct Discover {
    #[prost(uint64, tag = "1")]
    pub task_id: u64,
    #[prost(message, optional, tag = "2")]
    pub release: Option<ReleaseRef>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Discovery {
    #[prost(message, optional, tag = "1")]
    pub release: Option<ReleaseRef>,
    #[prost(uint64, tag = "2")]
    pub task_revision: u64,
    #[prost(message, repeated, tag = "3")]
    pub entries: Vec<DiscoveredEntry>,
    #[prost(message, optional, tag = "4")]
    pub window: Option<AdmissionWindow>,
    #[prost(uint32, optional, tag = "5")]
    pub next_step: Option<u32>,
    #[prost(message, optional, tag = "6")]
    pub planned_target: Option<Value>,
    #[prost(message, optional, tag = "7")]
    pub input_evidence: Option<InputEvidence>,
}

#[derive(Clone, PartialEq, Message)]
pub struct DiscoveredEntry {
    #[prost(message, optional, tag = "1")]
    pub entry: Option<VerifiedEntry>,
    #[prost(message, optional, tag = "2")]
    pub binding: Option<Binding>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Start {
    #[prost(message, optional, tag = "1")]
    pub request_id: Option<RequestId>,
    #[prost(uint64, tag = "2")]
    pub task_id: u64,
    #[prost(uint64, tag = "3")]
    pub task_revision: u64,
    #[prost(string, tag = "4")]
    pub entry_id: String,
    #[prost(message, optional, tag = "5")]
    pub binding: Option<Binding>,
    #[prost(message, optional, tag = "6")]
    pub target: Option<Value>,
    #[prost(uint64, tag = "7")]
    pub deadline_ms: u64,
    #[prost(message, optional, tag = "8")]
    pub release: Option<ReleaseRef>,
    #[prost(uint32, tag = "9")]
    pub step: u32,
    /// The original manual owner. Ordinary Start waits for its handback;
    /// StartSupportedHandoff requires the original live support.
    #[prost(uint64, optional, tag = "10")]
    pub handoff_from_execution_id: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecutionReceipt {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub task_id: u64,
    #[prost(uint64, tag = "3")]
    pub task_revision: u64,
    #[prost(string, tag = "4")]
    pub entry_id: String,
    #[prost(message, optional, tag = "5")]
    pub binding: Option<Binding>,
    #[prost(uint64, tag = "6")]
    pub deadline_ms: u64,
    #[prost(message, optional, tag = "7")]
    pub release: Option<ReleaseRef>,
    #[prost(uint32, tag = "8")]
    pub step: u32,
    #[prost(message, optional, tag = "9")]
    pub input_evidence: Option<InputEvidence>,
    /// The Start window when the Task has no lifetime deadline.
    #[prost(message, optional, tag = "10")]
    pub operation_window: Option<AdmissionWindow>,
    /// The original owner named by the admitted Start, if a handoff was requested.
    #[prost(uint64, optional, tag = "11")]
    pub handoff_from_execution_id: Option<u64>,
    /// The successor was admitted for transfer while its predecessor is powered.
    #[prost(bool, tag = "12")]
    pub supported_handoff: bool,
}

/// The original report, result slot and sample used by a dependent step.
#[derive(Clone, PartialEq, Message)]
pub struct InputEvidence {
    #[prost(message, optional, tag = "1")]
    pub report: Option<ReportQuery>,
    #[prost(string, tag = "2")]
    pub slot: String,
    #[prost(message, optional, tag = "3")]
    pub sample: Option<EvidenceRef>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Revise {
    #[prost(message, optional, tag = "1")]
    pub request_id: Option<RequestId>,
    #[prost(message, optional, tag = "2")]
    pub update: Option<ExecutionUpdate>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Query {
    #[prost(oneof = "ExecutionQuery", tags = "1, 2, 3, 4, 5, 6")]
    pub query: Option<ExecutionQuery>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum ExecutionQuery {
    #[prost(uint64, tag = "1")]
    ExecutionId(u64),
    #[prost(message, tag = "2")]
    Request(RequestId),
    #[prost(message, tag = "3")]
    Report(ReportQuery),
    #[prost(uint64, tag = "4")]
    Device(u64),
    /// Read the registered operations directly from the original Control source.
    #[prost(uint64, tag = "5")]
    ControlReceipts(u64),
    /// Read one recorded explicit Cancel or retry in the original execution.
    #[prost(message, tag = "6")]
    CancelRelease(CancelReleaseQuery),
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct CancelReleaseQuery {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub release_number: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct ReportQuery {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecutionRecord {
    #[prost(message, optional, tag = "1")]
    pub receipt: Option<ExecutionReceipt>,
    #[prost(enumeration = "ExecutionState", tag = "2")]
    pub state: i32,
    #[prost(message, optional, tag = "3")]
    pub report: Option<ExecutionReport>,
    #[prost(string, tag = "4")]
    pub reason: String,
    #[prost(uint64, tag = "5")]
    pub revision: u64,
    #[prost(uint64, optional, tag = "6")]
    pub effective_revision: Option<u64>,
    #[prost(uint64, tag = "7")]
    pub deadline_ms: u64,
    #[prost(message, optional, tag = "8")]
    pub choice: Option<ChoiceEvent>,
    #[prost(message, optional, tag = "9")]
    pub window: Option<AdmissionWindow>,
    #[prost(message, optional, tag = "10")]
    pub device: Option<DeviceAction>,
}

/// A device action and its original Robot Control operation numbers. The
/// operation number is scoped separately to acquisition, submission and release.
#[derive(Clone, PartialEq, Message)]
pub struct DeviceAction {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
    #[prost(uint64, tag = "3")]
    pub operation: u64,
    #[prost(string, tag = "4")]
    pub run_binding: String,
    #[prost(string, tag = "5")]
    pub mode: String,
    #[prost(uint32, tag = "6")]
    pub step: u32,
    #[prost(message, optional, tag = "7")]
    pub acquisition: Option<DeviceReceipt>,
    #[prost(message, optional, tag = "8")]
    pub submission: Option<DeviceReceipt>,
    #[prost(message, optional, tag = "9")]
    pub release: Option<DeviceReceipt>,
    /// The original Submit that enabled the manual motion grant.
    #[prost(message, optional, tag = "10")]
    pub preparation: Option<DeviceSubmission>,
    /// The first execution owns the grant for this manual motion Task.
    #[prost(message, optional, tag = "11")]
    pub locomotion_origin: Option<LocomotionOrigin>,
    /// Live Control readback from QueryDevice on the first execution. The
    /// device ledger retains only the original operation receipts.
    #[prost(message, optional, tag = "12")]
    pub locomotion_status: Option<DeviceReceipt>,
    /// The separately numbered recovery Release. The first Release stays in `release`.
    #[prost(message, optional, tag = "13")]
    pub recovery_release: Option<DeviceSubmission>,
    /// Inclusive bounds of the current manual Walk mode. Present only with a live status.
    #[prost(message, optional, tag = "14")]
    pub walk_control: Option<WalkControl>,
    /// The original explicit Cancel, distinct from protection and handback recovery.
    #[prost(message, optional, tag = "15")]
    pub cancel_release: Option<DeviceSubmission>,
    /// Current recovery eligibility reported by QueryDevice. It is not a device receipt.
    #[prost(enumeration = "HandbackRecoveryStatus", optional, tag = "16")]
    pub handback_recovery_status: Option<i32>,
    /// The requested retry of a failed explicit Cancel, or the latest on a query.
    /// The original result stays in `cancel_release`.
    #[prost(message, optional, tag = "17")]
    pub cancel_recovery_release: Option<DeviceSubmission>,
    /// Earlier terminal retries retained by the Runtime ledger. Public replies
    /// select an individual retry in `cancel_recovery_release`.
    #[prost(message, repeated, tag = "18")]
    pub cancel_recovery_history: Vec<DeviceSubmission>,
    /// The live owner sent the original `cancel_release` on its Control connection
    /// and is awaiting its disposition. This is a live projection, independent of
    /// the provider outcome. It is absent from stored and historical readbacks.
    #[prost(bool, tag = "19")]
    pub cancel_dispatched_by_owner: bool,

    /// Control monotonic time when Runtime received the confirmed original manual Release.
    /// Scoped to the execution's boot and present only for a directly confirmed handback.
    #[prost(uint64, optional, tag = "20")]
    pub ordinary_release_received_at_ns: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum HandbackRecoveryStatus {
    Unspecified = 0,
    WaitingForSettlement = 1,
    WaitingForControl = 2,
    Ready = 3,
    Unavailable = 4,
}

#[derive(Clone, PartialEq, Message)]
pub struct WalkControl {
    /// Two endpoints in metres per second, ordered from minimum to maximum.
    #[prost(double, repeated, tag = "1")]
    pub forward_m_per_s: Vec<f64>,
    /// Two endpoints in metres per second, ordered from minimum to maximum.
    #[prost(double, repeated, tag = "2")]
    pub lateral_m_per_s: Vec<f64>,
    /// Two endpoints in radians per second, ordered from minimum to maximum.
    #[prost(double, repeated, tag = "3")]
    pub yaw_rad_per_s: Vec<f64>,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct RecoverHandback {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    /// The observed failed explicit Cancel Release number. Use the same number
    /// on retransmission. Omit it for ordinary recovery or the first Cancel retry.
    #[prost(uint64, optional, tag = "2")]
    pub after_cancel_release: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Message)]
pub struct CancelLocomotion {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct LocomotionOrigin {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct DeviceSubmission {
    #[prost(uint64, tag = "1")]
    pub operation: u64,
    #[prost(message, optional, tag = "2")]
    pub receipt: Option<DeviceReceipt>,
}

/// The associated Robot Control SDK v1 outcome, encoded as a JSON value.
/// An empty outcome means no provider receipt has been confirmed for this operation.
#[derive(Clone, PartialEq, Message)]
pub struct DeviceReceipt {
    #[prost(bytes = "vec", tag = "1")]
    pub outcome: Vec<u8>,
    #[prost(string, tag = "2")]
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ExecutionState {
    Unspecified = 0,
    Admitted = 1,
    Finished = 2,
    Interrupted = 3,
    TimedOut = 4,
    Failed = 5,
    AwaitingEvidence = 6,
    Running = 7,
    Cancelling = 8,
    Cancelled = 9,
    TimingOut = 10,
    AwaitingChoice = 11,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecutionReport {
    /// Original skill output. Consult the corresponding effect verdict before using a value as established evidence.
    #[prost(message, optional, tag = "1")]
    pub program: Option<ProgramResult>,
    /// Effect verdicts are authoritative for whether the skill output establishes each result slot.
    #[prost(message, optional, tag = "2")]
    pub effects: Option<EffectResult>,
    #[prost(uint64, tag = "3")]
    pub sealed_at_ms: u64,
    #[prost(string, tag = "4")]
    pub clock_epoch: String,
    #[prost(message, optional, tag = "5")]
    pub observation: Option<Observation>,
    #[prost(message, optional, tag = "6")]
    pub walk_motion: Option<crate::skill::WalkMotion>,
    #[prost(message, optional, tag = "7")]
    pub terminal_posture: Option<crate::skill::TerminalPosture>,
}

/// Cancels an admitted execution or records a cancellation against an original Start.
#[derive(Clone, PartialEq, Message)]
pub struct Cancel {
    #[prost(oneof = "CancelTarget", tags = "1, 2")]
    pub target: Option<CancelTarget>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum CancelTarget {
    #[prost(uint64, tag = "1")]
    ExecutionId(u64),
    #[prost(message, tag = "2")]
    OriginalStart(RequestId),
}

#[derive(Clone, PartialEq, Message)]
pub struct CancelReceipt {
    #[prost(uint64, optional, tag = "1")]
    pub execution_id: Option<u64>,
    #[prost(enumeration = "Cancellation", tag = "2")]
    pub disposition: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum Cancellation {
    Unspecified = 0,
    RecordedBeforeAdmission = 1,
    Requested = 2,
    Settled = 3,
    AlreadyTerminal = 4,
}
