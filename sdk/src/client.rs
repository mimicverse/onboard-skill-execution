// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io;
use std::ops::Deref;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::execution::{
    Cancel, CancelReceipt, CancelReleaseQuery, CancelTarget, DeviceAction, DeviceSubmission,
    Discover, Discovery, ExecutionQuery, ExecutionReceipt, ExecutionRecord, ExecutionReport, Query,
    ReportQuery, Revise, RevisionReceipt, Start,
};
use crate::identity::RequestId;
use crate::wire::{Operation, Outcome, Reply, Request};

use onboard_task_api::client::Client as TaskClient;
pub use onboard_task_api::client::ClientError;
#[doc(hidden)]
pub use onboard_task_api::client::DeadlineStream;

/// Local Unix-socket client for Skill Execution discovery, execution, and Task API calls.
pub struct Client {
    task: TaskClient,
}

impl Deref for Client {
    type Target = TaskClient;

    fn deref(&self) -> &Self::Target {
        &self.task
    }
}

impl Client {
    pub fn new(endpoint: impl AsRef<Path>, io_timeout: Duration) -> io::Result<Self> {
        Ok(Self {
            task: TaskClient::new(endpoint, io_timeout)?,
        })
    }

    /// Uses the supplied local deadline for every exchange on this client.
    pub fn new_until(endpoint: impl AsRef<Path>, deadline: Instant) -> io::Result<Self> {
        Ok(Self {
            task: TaskClient::new_until(endpoint, deadline)?,
        })
    }

    pub fn discover(&self, request: Discover) -> Result<Discovery, ClientError> {
        match self.call(Operation::Discover(request))? {
            Outcome::Discovery(discovery) => Ok(discovery),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn start(&self, request: Start) -> Result<ExecutionReceipt, ClientError> {
        self.start_reply(Operation::Start(request))
    }

    /// Starts a simulation successor while Control still owns the predecessor's
    /// support. A Runtime that does not support it rejects the operation.
    pub fn start_supported_handoff(&self, request: Start) -> Result<ExecutionReceipt, ClientError> {
        self.start_reply(Operation::StartSupportedHandoff(request))
    }

    fn start_reply(&self, operation: Operation) -> Result<ExecutionReceipt, ClientError> {
        match self.call(operation)? {
            Outcome::ExecutionReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn query(&self, query: ExecutionQuery) -> Result<ExecutionRecord, ClientError> {
        match self.call(Operation::Query(Query { query: Some(query) }))? {
            Outcome::ExecutionRecord(record) => Ok(record),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn revise(&self, request: Revise) -> Result<RevisionReceipt, ClientError> {
        self.revision_reply(Operation::Revise(request))
    }

    pub fn query_revision(&self, id: RequestId) -> Result<RevisionReceipt, ClientError> {
        self.revision_reply(Operation::Query(Query {
            query: Some(ExecutionQuery::Request(id)),
        }))
    }

    pub fn query_report(
        &self,
        execution_id: u64,
        revision: u64,
    ) -> Result<ExecutionReport, ClientError> {
        let query = ExecutionQuery::Report(ReportQuery {
            execution_id,
            revision,
        });
        match self.call(Operation::Query(Query { query: Some(query) }))? {
            Outcome::HistoricalReport(report) => Ok(report),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    /// Reads recorded dispositions and reconciles outstanding operations when possible.
    pub fn query_device(&self, execution_id: u64) -> Result<DeviceAction, ClientError> {
        self.device_reply(ExecutionQuery::Device(execution_id))
    }

    /// Requires a fresh Control reply for each registered operation of this execution.
    pub fn query_control_receipts(&self, execution_id: u64) -> Result<DeviceAction, ClientError> {
        self.device_reply(ExecutionQuery::ControlReceipts(execution_id))
    }

    /// Reads the original execution's recorded receipt for one explicit Cancel Release.
    /// A pending receipt can still be reconciled by `query_device`.
    pub fn query_cancel_release(
        &self,
        execution_id: u64,
        release_number: u64,
    ) -> Result<DeviceSubmission, ClientError> {
        let query = ExecutionQuery::CancelRelease(CancelReleaseQuery {
            execution_id,
            release_number,
        });
        match self.call(Operation::Query(Query { query: Some(query) }))? {
            Outcome::CancelReleaseReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    fn device_reply(&self, query: ExecutionQuery) -> Result<DeviceAction, ClientError> {
        match self.call(Operation::Query(Query { query: Some(query) }))? {
            Outcome::Device(action) => Ok(action),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    /// Reconciles a failed handback using the original execution.
    /// After a failed explicit Cancel, retries that Cancel on its own Release number.
    pub fn recover_handback(&self, execution_id: u64) -> Result<DeviceAction, ClientError> {
        self.recover_handback_request(execution_id, None)
    }

    /// Requests recovery after the specified failed explicit Cancel Release.
    /// Reuse that Release number to retrieve or reconcile the same retry.
    pub fn recover_handback_after(
        &self,
        execution_id: u64,
        failed_cancel_release: u64,
    ) -> Result<DeviceAction, ClientError> {
        self.recover_handback_request(execution_id, Some(failed_cancel_release))
    }

    fn recover_handback_request(
        &self,
        execution_id: u64,
        after_cancel_release: Option<u64>,
    ) -> Result<DeviceAction, ClientError> {
        let request = crate::execution::RecoverHandback {
            execution_id,
            after_cancel_release,
        };
        match self.call(Operation::RecoverHandback(request))? {
            Outcome::Device(action) => Ok(action),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    /// Explicitly cancels the original manual execution. Retry with the same execution ID.
    /// An operation number of zero confirms cancellation before any device operation was staged.
    /// A denied acquisition retains its original receipt and needs no Release.
    pub fn cancel_locomotion(&self, execution_id: u64) -> Result<DeviceAction, ClientError> {
        let request = crate::execution::CancelLocomotion { execution_id };
        match self.call(Operation::CancelLocomotion(request))? {
            Outcome::Device(action) => Ok(action),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn cancel(&self, target: CancelTarget) -> Result<CancelReceipt, ClientError> {
        match self.call(Operation::Cancel(Cancel {
            target: Some(target),
        }))? {
            Outcome::CancelReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    fn revision_reply(&self, operation: Operation) -> Result<RevisionReceipt, ClientError> {
        match self.call(operation)? {
            Outcome::RevisionReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    fn call(&self, operation: Operation) -> Result<Outcome, ClientError> {
        self.task
            .exchange::<_, Reply>(&Request::for_operation(operation.interface(), operation))?
            .into_outcome()
    }
}
