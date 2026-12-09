// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::{Enumeration, Message, Oneof};

use crate::choice::{ChoiceEvent, ExecutionUpdate};
use crate::identity::{AdmissionWindow, ReleaseRef, RequestId};
use crate::value::Value;

#[derive(Clone, PartialEq, Message)]
pub struct TaskPreflight {
    #[prost(uint64, tag = "1")]
    pub deadline_ms: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct TaskAdmission {
    #[prost(string, tag = "1")]
    pub principal: String,
    #[prost(uint64, tag = "2")]
    pub now_ms: u64,
    #[prost(message, optional, tag = "3")]
    pub window: Option<AdmissionWindow>,
    #[prost(message, optional, tag = "4")]
    pub release: Option<ReleaseRef>,
    #[prost(uint64, tag = "5")]
    pub finalization_bound_ms: u64,
}

/// The committed admission gate, without issuing an admission window.
#[derive(Clone, PartialEq, Message)]
pub struct TaskAdmissionStatus {
    #[prost(enumeration = "AdmissionState", tag = "1")]
    pub state: i32,
    #[prost(uint64, tag = "2")]
    pub generation: u64,
    #[prost(string, tag = "3")]
    pub clock_epoch: String,
    #[prost(message, optional, tag = "4")]
    pub release: Option<ReleaseRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum AdmissionState {
    Unspecified = 0,
    Prepared = 1,
    Open = 2,
    Closed = 3,
}

#[derive(Clone, PartialEq, Message)]
pub struct SubmitTask {
    #[prost(message, optional, tag = "1")]
    pub request_id: Option<RequestId>,
    #[prost(message, optional, tag = "2")]
    pub release: Option<ReleaseRef>,
    #[prost(string, tag = "3")]
    pub goal: String,
    #[prost(string, tag = "4")]
    pub object: String,
    /// The direct contract ID, or the configured method ID when method_version is set.
    #[prost(string, tag = "5")]
    pub contract_id: String,
    #[prost(enumeration = "OrchestrationMode", tag = "6")]
    pub orchestration_mode: i32,
    #[prost(enumeration = "Guarantee", tag = "7")]
    pub guarantee: i32,
    /// Selects a configured method, including a method with one step.
    #[prost(string, optional, tag = "8")]
    pub method_version: Option<String>,
    /// Targets for the ordered steps of the selected task method.
    #[prost(message, repeated, tag = "9")]
    pub targets: Vec<Value>,
}

/// Withdraw the task associated with this original submission, or close its
/// admission if the submission has not arrived. Reuse the same original on retry.
#[derive(Clone, PartialEq, Message)]
pub struct WithdrawSubmission {
    #[prost(message, optional, tag = "1")]
    pub submission: Option<RequestId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum OrchestrationMode {
    Unspecified = 0,
    ApplicationDriven = 1,
    ExecutorDriven = 2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum Guarantee {
    Unspecified = 0,
    BestEffort = 1,
}

#[derive(Clone, PartialEq, Message)]
pub struct TaskReceipt {
    #[prost(uint64, tag = "1")]
    pub task_id: u64,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
    #[prost(message, optional, tag = "3")]
    pub release: Option<ReleaseRef>,
    #[prost(string, tag = "4")]
    pub contract_id: String,
    #[prost(string, tag = "5")]
    pub driver: String,
    #[prost(enumeration = "OrchestrationMode", tag = "6")]
    pub orchestration_mode: i32,
    #[prost(enumeration = "Guarantee", tag = "7")]
    pub guarantee: i32,
    #[prost(message, optional, tag = "8")]
    pub window: Option<AdmissionWindow>,
    #[prost(string, optional, tag = "9")]
    pub method_version: Option<String>,
    #[prost(string, tag = "10")]
    pub goal: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct AmendTask {
    #[prost(message, optional, tag = "1")]
    pub request_id: Option<RequestId>,
    #[prost(uint64, tag = "2")]
    pub expected_revision: u64,
    #[prost(oneof = "Amendment", tags = "3, 4")]
    pub amendment: Option<Amendment>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum Amendment {
    #[prost(message, tag = "3")]
    Change(TaskChange),
    #[prost(bool, tag = "4")]
    Withdraw(bool),
}

#[derive(Clone, PartialEq, Message)]
pub struct TaskChange {
    #[prost(string, tag = "1")]
    pub goal: String,
    #[prost(message, repeated, tag = "2")]
    pub targets: Vec<Value>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AmendmentReceipt {
    #[prost(message, optional, tag = "1")]
    pub task: Option<TaskReceipt>,
    #[prost(enumeration = "TaskState", tag = "2")]
    pub state: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct AnswerTaskChoice {
    #[prost(message, optional, tag = "1")]
    pub request_id: Option<RequestId>,
    #[prost(message, optional, tag = "2")]
    pub update: Option<ExecutionUpdate>,
}

#[derive(Clone, PartialEq, Message)]
pub struct QueryTask {
    #[prost(oneof = "TaskQuery", tags = "1, 2, 3, 4")]
    pub query: Option<TaskQuery>,
}

#[derive(Clone, PartialEq, Oneof)]
pub enum TaskQuery {
    #[prost(uint64, tag = "1")]
    TaskId(u64),
    #[prost(message, tag = "2")]
    Submission(RequestId),
    #[prost(message, tag = "3")]
    TaskOperation(RequestId),
    #[prost(message, tag = "4")]
    AdmissionStatus(()),
}

#[derive(Clone, PartialEq, Message)]
pub struct TaskRecord {
    #[prost(message, optional, tag = "1")]
    pub receipt: Option<TaskReceipt>,
    #[prost(enumeration = "TaskState", tag = "2")]
    pub state: i32,
    #[prost(uint64, repeated, tag = "3")]
    pub executions: Vec<u64>,
    #[prost(string, tag = "4")]
    pub reason: String,
    #[prost(uint32, optional, tag = "5")]
    pub next_step: Option<u32>,
    #[prost(message, repeated, tag = "6")]
    pub choices: Vec<ChoiceEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum TaskState {
    Unspecified = 0,
    Active = 1,
    Succeeded = 2,
    Interrupted = 3,
    TimedOut = 4,
}
