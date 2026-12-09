// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use prost::{Enumeration, Message};

use crate::identity::Binding;
use crate::value::{Observation, Value};

#[derive(Clone, PartialEq, Message)]
pub struct ChoiceContract {
    #[prost(enumeration = "ChoiceAuthority", tag = "1")]
    pub authority: i32,
    #[prost(string, tag = "2")]
    pub prompt: String,
    #[prost(message, repeated, tag = "3")]
    pub options: Vec<Value>,
    #[prost(uint64, tag = "4")]
    pub minimum_decision_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum ChoiceAuthority {
    Unspecified = 0,
    Delegator = 1,
    Advancer = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExecutionUpdate {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub task_revision: u64,
    #[prost(uint64, tag = "3")]
    pub expected_revision: u64,
    #[prost(message, optional, tag = "4")]
    pub binding: Option<Binding>,
    #[prost(message, optional, tag = "5")]
    pub target: Option<Value>,
    #[prost(uint64, tag = "6")]
    pub deadline_ms: u64,
    #[prost(uint64, optional, tag = "7")]
    pub event_id: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
pub struct RevisionReceipt {
    #[prost(uint64, tag = "1")]
    pub execution_id: u64,
    #[prost(uint64, tag = "2")]
    pub revision: u64,
    #[prost(uint64, optional, tag = "3")]
    pub consumed_event_id: Option<u64>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ChoiceEvent {
    #[prost(uint64, tag = "1")]
    pub id: u64,
    #[prost(uint64, tag = "2")]
    pub execution_id: u64,
    #[prost(uint64, tag = "3")]
    pub revision: u64,
    #[prost(uint64, tag = "4")]
    pub deadline_ms: u64,
    #[prost(string, tag = "5")]
    pub responder: String,
    #[prost(message, optional, tag = "6")]
    pub contract: Option<ChoiceContract>,
    #[prost(message, optional, tag = "7")]
    pub observation: Option<Observation>,
}
