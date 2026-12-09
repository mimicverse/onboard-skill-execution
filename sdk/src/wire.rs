// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Length-prefixed Protobuf for Task and Skill Execution.

use crate::execution;
pub use onboard_task_api::wire::{
    Failure, FailureCode, FrameReader, Interface, MAX_FRAME_BYTES, PROTOCOL_VERSION,
    QUERY_ENVELOPE_VERSION, encode_frame, read_frame, write_frame,
};

onboard_task_api::define_task_wire! {
    requests {
        20 => Discover(execution::Discover),
        21 => Start(execution::Start),
        22 => Query(execution::Query),
        23 => Cancel(execution::Cancel),
        24 => Revise(execution::Revise),
        25 => RecoverHandback(execution::RecoverHandback),
        26 => CancelLocomotion(execution::CancelLocomotion),
        27 => StartSupportedHandoff(execution::Start),
    }
    replies {
        20 => Discovery(execution::Discovery),
        21 => ExecutionReceipt(execution::ExecutionReceipt),
        22 => ExecutionRecord(execution::ExecutionRecord),
        23 => CancelReceipt(execution::CancelReceipt),
        25 => HistoricalReport(execution::ExecutionReport),
        26 => Device(execution::DeviceAction),
        27 => CancelReleaseReceipt(execution::DeviceSubmission),
    }
}

impl Operation {
    pub fn interface(&self) -> Interface {
        match self {
            Self::TaskPreflight(_)
            | Self::SubmitTask(_)
            | Self::QueryTask(_)
            | Self::AmendTask(_)
            | Self::AnswerTaskChoice(_)
            | Self::WithdrawSubmission(_) => Interface::Task,
            Self::Discover(_)
            | Self::Start(_)
            | Self::StartSupportedHandoff(_)
            | Self::Query(_)
            | Self::Cancel(_)
            | Self::Revise(_)
            | Self::RecoverHandback(_)
            | Self::CancelLocomotion(_) => Interface::SkillExecution,
        }
    }
}
