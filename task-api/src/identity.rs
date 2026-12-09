// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::{Enumeration, Message};

/// A host-issued scope for first admission. Time is measured on the named boot clock.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct AdmissionWindow {
    #[prost(uint64, tag = "1")]
    pub generation: u64,
    #[prost(string, tag = "2")]
    pub clock_epoch: String,
    #[prost(uint64, tag = "3")]
    pub deadline_ms: u64,
    #[prost(uint64, tag = "4")]
    pub query_until_ms: u64,
    #[prost(string, tag = "5")]
    pub retention_policy: String,
    #[prost(uint64, tag = "6")]
    pub task_id: u64,
}

/// Identity encoding remains readable independently of the operation's protocol version.
#[derive(Clone, PartialEq, Eq, Message)]
pub struct RequestId {
    #[prost(string, tag = "1")]
    pub principal: String,
    #[prost(string, tag = "2")]
    pub operation_id: String,
    #[prost(enumeration = "OperationKind", tag = "3")]
    pub kind: i32,
    #[prost(message, optional, tag = "4")]
    pub window: Option<AdmissionWindow>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum OperationKind {
    Unspecified = 0,
    SubmitTask = 1,
    Start = 2,
    Revise = 3,
    AmendTask = 4,
    AnswerTaskChoice = 5,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct ReleaseRef {
    #[prost(string, tag = "1")]
    pub publisher: String,
    #[prost(string, tag = "2")]
    pub library: String,
    #[prost(string, tag = "3")]
    pub version: String,
    #[prost(bytes = "vec", tag = "4")]
    pub sha256: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct TypeRef {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub version: String,
    #[prost(string, tag = "3")]
    pub unit: String,
    #[prost(string, tag = "4")]
    pub reference_frame: String,
    #[prost(enumeration = "ValueEncoding", tag = "5")]
    pub encoding: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ValueEncoding {
    Unspecified = 0,
    Boolean = 1,
    SignedInteger = 2,
    WalkTarget = 3,
}

#[derive(Clone, PartialEq, Eq, Message)]
pub struct Binding {
    #[prost(string, tag = "1")]
    pub id: String,
    #[prost(uint64, tag = "2")]
    pub generation: u64,
    #[prost(string, tag = "3")]
    pub role: String,
    #[prost(string, tag = "4")]
    pub object: String,
    #[prost(string, tag = "5")]
    pub evidence_source: String,
    #[prost(uint64, tag = "6")]
    pub scope_version: u64,
}
