// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

//! Task API v1 envelopes and local frame encoding.

use std::io::{self, Read, Write};

use prost::{Enumeration, Message};

pub const PROTOCOL_VERSION: u32 = include!("protocol-version");
pub const QUERY_ENVELOPE_VERSION: u32 = 1;
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum Interface {
    Unspecified = 0,
    Task = 1,
    SkillExecution = 2,
}

#[derive(Clone, PartialEq, Message)]
pub struct Failure {
    #[prost(enumeration = "FailureCode", tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Enumeration)]
#[repr(i32)]
pub enum FailureCode {
    Unspecified = 0,
    ProtocolMismatch = 1,
    InvalidRequest = 2,
    Forbidden = 3,
    Conflict = 4,
    Expired = 5,
    NotAdmitted = 6,
    PendingReconciliation = 7,
    TaskClosed = 8,
    CapacityUnavailable = 9,
    Unavailable = 10,
    ReleaseMismatch = 11,
    BindingMismatch = 12,
    Configuration = 13,
    Cancelled = 14,
}

pub fn write_frame<M: Message>(mut stream: impl Write, message: &M) -> io::Result<()> {
    stream.write_all(&encode_frame(message)?)
}

#[doc(hidden)]
pub fn encode_frame<M: Message>(message: &M) -> io::Result<Vec<u8>> {
    let size = message.encoded_len();
    if size == 0 || size > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid frame length",
        ));
    }
    let mut frame = Vec::with_capacity(size + 4);
    frame.extend_from_slice(&(size as u32).to_be_bytes());
    message.encode(&mut frame).map_err(io::Error::other)?;
    Ok(frame)
}

pub fn read_frame<M: Message + Default>(stream: impl Read) -> io::Result<M> {
    FrameReader::default().read(stream)
}

/// Retains an incomplete frame when the stream cannot currently supply data.
#[doc(hidden)]
#[derive(Default)]
pub struct FrameReader {
    header: [u8; 4],
    header_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl FrameReader {
    pub fn read<M: Message + Default>(&mut self, mut stream: impl Read) -> io::Result<M> {
        read_remaining(&mut stream, &mut self.header, &mut self.header_read)?;
        if self.body.is_empty() {
            let size = u32::from_be_bytes(self.header) as usize;
            if size == 0 || size > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid frame length",
                ));
            }
            self.body.resize(size, 0);
        }
        read_remaining(&mut stream, &mut self.body, &mut self.body_read)?;
        let message = M::decode(self.body.as_slice()).map_err(io::Error::other);
        *self = Self::default();
        message
    }
}

fn read_remaining(stream: &mut impl Read, buffer: &mut [u8], offset: &mut usize) -> io::Result<()> {
    while *offset < buffer.len() {
        match stream.read(&mut buffer[*offset..]) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => *offset += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Defines the v1 envelope with its canonical Task fields and optional sibling fields.
#[doc(hidden)]
#[macro_export]
macro_rules! define_task_wire {
    (
        requests { $($request_tag:literal => $request:ident($request_type:path),)* }
        replies { $($reply_tag:literal => $reply:ident($reply_type:path),)* }
    ) => {
        $crate::define_task_wire!(@requests
            10 => TaskPreflight($crate::task::TaskPreflight),
            11 => SubmitTask($crate::task::SubmitTask),
            12 => QueryTask($crate::task::QueryTask),
            13 => AmendTask($crate::task::AmendTask),
            14 => AnswerTaskChoice($crate::task::AnswerTaskChoice),
            15 => WithdrawSubmission($crate::task::WithdrawSubmission),
            $($request_tag => $request($request_type),)*
        );
        $crate::define_task_wire!(@replies
            1 => Failure($crate::wire::Failure),
            10 => TaskAdmission($crate::task::TaskAdmission),
            11 => TaskReceipt($crate::task::TaskReceipt),
            12 => TaskRecord($crate::task::TaskRecord),
            13 => AmendmentReceipt($crate::task::AmendmentReceipt),
            14 => TaskAdmissionStatus($crate::task::TaskAdmissionStatus),
            24 => RevisionReceipt($crate::choice::RevisionReceipt),
            $($reply_tag => $reply($reply_type),)*
        );
    };
    (@requests $($tag:literal => $name:ident($type:path),)*) => {
        /// The original-operation query remains readable across protocol versions.
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Request {
            #[prost(enumeration = "Interface", tag = 1)]
            pub interface: i32,
            #[prost(uint32, tag = 2)]
            pub version: u32,
            #[prost(uint32, tag = 3)]
            pub envelope_version: u32,
            #[prost(oneof = "Operation", tags($($tag),*))]
            pub operation: Option<Operation>,
        }

        impl Request {
            #[doc(hidden)]
            pub fn for_operation(interface: Interface, operation: Operation) -> Self {
                Self {
                    interface: interface as i32,
                    version: $crate::wire::PROTOCOL_VERSION,
                    envelope_version: $crate::wire::QUERY_ENVELOPE_VERSION,
                    operation: Some(operation),
                }
            }
        }

        #[derive(Clone, PartialEq, ::prost::Oneof)]
        pub enum Operation {
            $(#[prost(message, tag = $tag)] $name($type),)*
        }
    };
    (@replies $($tag:literal => $name:ident($type:path),)*) => {
        #[derive(Clone, PartialEq, ::prost::Message)]
        pub struct Reply {
            #[prost(oneof = "Outcome", tags($($tag),*))]
            pub outcome: Option<Outcome>,
        }

        #[cfg(unix)]
        impl Reply {
            #[doc(hidden)]
            pub fn into_outcome(self) -> Result<Outcome, $crate::client::ClientError> {
                use $crate::client::ClientError;
                match self.outcome {
                    Some(Outcome::Failure(failure)) => Err(ClientError::Rejected(failure)),
                    Some(outcome) => Ok(outcome),
                    None => Err(ClientError::UnexpectedOutcome),
                }
            }
        }

        #[derive(Clone, PartialEq, ::prost::Oneof)]
        #[allow(
            clippy::large_enum_variant,
            reason = "Keep decoded replies inline without allocating a box per query"
        )]
        pub enum Outcome {
            $(#[prost(message, tag = $tag)] $name($type),)*
        }
    };
}

define_task_wire! {
    requests {}
    replies {}
}
