// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use prost::Message;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::net::{self, AddressFamily, SocketAddrUnix, SocketType};

use crate::choice::RevisionReceipt;
use crate::identity::RequestId;
use crate::task::{
    AmendTask, AmendmentReceipt, AnswerTaskChoice, QueryTask, SubmitTask, TaskAdmission,
    TaskPreflight, TaskQuery, TaskReceipt, TaskRecord, WithdrawSubmission,
};
use crate::wire::{self, Failure, Interface, Operation, Outcome, Reply, Request};

/// Error returned by a local Task API or Skill Execution client call.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("local task API transport failed: {0}")]
    Transport(#[from] io::Error),
    #[error("task API request failed ({:?}): {}", .0.code(), .0.detail)]
    Rejected(Failure),
    #[error("unexpected outcome from the task API endpoint")]
    UnexpectedOutcome,
}

/// Outcome of attempting to withdraw a Task submission before admission.
pub enum SubmissionWithdrawal {
    PreventedAdmission,
    Task(Box<TaskRecord>),
}

/// Local Unix-socket client for the versioned Task API v1 endpoint.
pub struct Client {
    endpoint: PathBuf,
    deadline: Deadline,
}

enum Deadline {
    PerExchange(Duration),
    Fixed(Instant),
}

impl Client {
    /// Uses a fresh total I/O budget for each exchange.
    pub fn new(endpoint: impl AsRef<Path>, io_timeout: Duration) -> io::Result<Self> {
        if io_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a positive I/O timeout is required",
            ));
        }
        Self::at(endpoint, Deadline::PerExchange(io_timeout))
    }

    /// Uses the supplied local deadline for every exchange on this client.
    /// An expired exchange returns a transport timeout without opening a socket.
    pub fn new_until(endpoint: impl AsRef<Path>, deadline: Instant) -> io::Result<Self> {
        Self::at(endpoint, Deadline::Fixed(deadline))
    }

    fn at(endpoint: impl AsRef<Path>, deadline: Deadline) -> io::Result<Self> {
        let endpoint = endpoint.as_ref();
        if !endpoint.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an absolute endpoint is required",
            ));
        }
        Ok(Self {
            endpoint: endpoint.to_owned(),
            deadline,
        })
    }

    pub fn preflight(&self, deadline_ms: u64) -> Result<TaskAdmission, ClientError> {
        match self.call(Operation::TaskPreflight(TaskPreflight { deadline_ms }))? {
            Outcome::TaskAdmission(admission) => Ok(admission),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn submit_task(&self, request: SubmitTask) -> Result<TaskReceipt, ClientError> {
        match self.call(Operation::SubmitTask(request))? {
            Outcome::TaskReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn withdraw_submission(
        &self,
        submission: RequestId,
    ) -> Result<SubmissionWithdrawal, ClientError> {
        match self.call(Operation::WithdrawSubmission(WithdrawSubmission {
            submission: Some(submission),
        })) {
            Ok(Outcome::TaskRecord(record)) => Ok(SubmissionWithdrawal::Task(Box::new(record))),
            Ok(_) => Err(ClientError::UnexpectedOutcome),
            Err(ClientError::Rejected(failure))
                if failure.code() == wire::FailureCode::Cancelled =>
            {
                Ok(SubmissionWithdrawal::PreventedAdmission)
            }
            Err(error) => Err(error),
        }
    }

    pub fn query_task(&self, query: TaskQuery) -> Result<TaskRecord, ClientError> {
        match self.call(Operation::QueryTask(QueryTask { query: Some(query) }))? {
            Outcome::TaskRecord(record) => Ok(record),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn amend_task(&self, request: AmendTask) -> Result<AmendmentReceipt, ClientError> {
        match self.call(Operation::AmendTask(request))? {
            Outcome::AmendmentReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn query_task_operation(&self, id: RequestId) -> Result<AmendmentReceipt, ClientError> {
        match self.call(Operation::QueryTask(QueryTask {
            query: Some(TaskQuery::TaskOperation(id)),
        }))? {
            Outcome::AmendmentReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    pub fn answer_task_choice(
        &self,
        request: AnswerTaskChoice,
    ) -> Result<RevisionReceipt, ClientError> {
        self.revision_reply(Operation::AnswerTaskChoice(request))
    }

    pub fn query_choice_answer(&self, id: RequestId) -> Result<RevisionReceipt, ClientError> {
        self.revision_reply(Operation::QueryTask(QueryTask {
            query: Some(TaskQuery::TaskOperation(id)),
        }))
    }

    fn revision_reply(&self, operation: Operation) -> Result<RevisionReceipt, ClientError> {
        match self.call(operation)? {
            Outcome::RevisionReceipt(receipt) => Ok(receipt),
            _ => Err(ClientError::UnexpectedOutcome),
        }
    }

    fn call(&self, operation: Operation) -> Result<Outcome, ClientError> {
        self.exchange::<_, Reply>(&Request::for_operation(Interface::Task, operation))?
            .into_outcome()
    }

    /// Uses the same endpoint and frame transport for the sibling Skill Execution binding.
    #[doc(hidden)]
    pub fn exchange<Q: Message, R: Message + Default>(&self, request: &Q) -> io::Result<R> {
        let deadline = match self.deadline {
            Deadline::PerExchange(timeout) => {
                Instant::now().checked_add(timeout).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "I/O timeout is out of range")
                })?
            }
            Deadline::Fixed(deadline) => deadline,
        };
        let mut stream = DeadlineStream::connect(&self.endpoint, deadline)?;
        wire::write_frame(&mut stream, request)?;
        let reply = wire::read_frame(&mut stream)?;
        remaining(deadline)?;
        Ok(reply)
    }
}

/// Bounded Unix stream shared by the local Task API client and runtime transport.
#[doc(hidden)]
pub struct DeadlineStream {
    socket: UnixStream,
    deadline: Instant,
}

impl DeadlineStream {
    pub fn new(socket: UnixStream, timeout: Duration) -> Self {
        Self::until(socket, Instant::now() + timeout)
    }

    pub fn until(socket: UnixStream, deadline: Instant) -> Self {
        Self { socket, deadline }
    }

    pub fn socket(&self) -> &UnixStream {
        &self.socket
    }

    pub fn into_inner(self) -> UnixStream {
        self.socket
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn remaining(&self) -> io::Result<Duration> {
        remaining(self.deadline)
    }

    pub fn connect(endpoint: &Path, deadline: Instant) -> io::Result<Self> {
        remaining(deadline)?;
        let address = SocketAddrUnix::new(endpoint)?;
        let stream = Self {
            socket: nonblocking_socket()?,
            deadline,
        };
        remaining(deadline)?;
        match net::connect(&stream.socket, &address) {
            Ok(()) => {}
            Err(Errno::INPROGRESS | Errno::INTR) => {
                stream.wait(PollFlags::OUT)?;
                net::sockopt::socket_error(&stream.socket)??;
                stream.socket.peer_addr()?;
            }
            // A full Linux Unix backlog returns EAGAIN without starting a connection.
            Err(error) => return Err(error.into()),
        }
        Ok(stream)
    }

    fn wait(&self, events: PollFlags) -> io::Result<()> {
        let mut sockets = [PollFd::new(&self.socket, events)];
        loop {
            let timeout =
                Timespec::try_from(remaining(self.deadline)?).map_err(io::Error::other)?;
            match poll(&mut sockets, Some(&timeout)) {
                Ok(0) => return Err(timed_out()),
                Ok(_) => return remaining(self.deadline).map(|_| ()),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn transfer(
        &self,
        events: PollFlags,
        mut operation: impl FnMut(&UnixStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            self.wait(events)?;
            match operation(&self.socket) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.transfer(PollFlags::IN, |mut socket| socket.read(bytes))
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.transfer(PollFlags::OUT, |mut socket| socket.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn nonblocking_socket() -> io::Result<UnixStream> {
    use rustix::net::SocketFlags;

    Ok(net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?
    .into())
}

#[cfg(not(target_os = "linux"))]
fn nonblocking_socket() -> io::Result<UnixStream> {
    use rustix::io::{FdFlags, fcntl_setfd};

    let socket = UnixStream::from(net::socket(AddressFamily::UNIX, SocketType::STREAM, None)?);
    fcntl_setfd(&socket, FdFlags::CLOEXEC)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(timed_out());
    }
    Ok(remaining)
}

fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "local request I/O deadline reached",
    )
}
