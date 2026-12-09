// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::ffi::OsStr;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::{ffi::OsStrExt, net::UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use onboard_skill_execution_sdk::skill::{Scalar, Value};
use rustix::net::SocketAddrUnix;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::catalog::format_digest;
use crate::decision::{ChoiceSnapshot, DecisionReply, LocalSelection};
use crate::local_io::{DeadlineStream, connect_local};
use crate::{Error, Result};

const VERSION: u32 = include!("../../s2-host/src/bridge-version.json");
const MAX_BRIDGE_FRAME_BYTES: usize = include!("../../s2-host/src/bridge-max-frame-bytes.json");

/// A Memory revision held by the release and eligible for authorization by the host.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryRevision {
    pub asset: String,
    pub revision: String,
}

/// The assembly binds a local S2 endpoint and its fixed Memory references.
pub struct S2DecisionPort {
    address: SocketAddrUnix,
    memories: Vec<MemoryRevision>,
    frame_bytes: usize,
}

impl S2DecisionPort {
    pub fn new(socket: PathBuf, memories: Vec<MemoryRevision>, frame_bytes: usize) -> Result<Self> {
        if !socket.is_absolute()
            || frame_bytes == 0
            || frame_bytes > MAX_BRIDGE_FRAME_BYTES
            || memories.iter().enumerate().any(|(index, memory)| {
                memory.asset.is_empty()
                    || memory.revision.is_empty()
                    || memories[..index]
                        .iter()
                        .any(|prior| prior.asset == memory.asset)
            })
        {
            return Err(Error::config(
                "invalid S2 socket, frame limit, or Memory references",
            ));
        }
        let address = SocketAddrUnix::new(&socket)
            .map_err(|_| Error::config("invalid S2 Unix socket path"))?;
        Ok(Self {
            address,
            memories,
            frame_bytes,
        })
    }

    pub(crate) fn bridge_endpoint(&self) -> (&Path, usize) {
        let path = self.address.path_bytes().expect("pathname S2 address");
        (Path::new(OsStr::from_bytes(path)), self.frame_bytes)
    }

    pub(crate) fn connect(&self) -> io::Result<UnixStream> {
        connect_local(&self.address)
    }

    pub(crate) fn evaluate(
        &self,
        stream: UnixStream,
        snapshot: &ChoiceSnapshot,
        mut still_current: impl FnMut() -> bool,
    ) -> io::Result<Option<DecisionReply>> {
        let expires = snapshot.deadline_ms.saturating_sub(crate::now_ms());
        if expires == 0 || !still_current() {
            return Ok(None);
        }
        let mut channel =
            BufReader::new(DeadlineStream::new(stream, Duration::from_millis(expires)));
        let Some(sample) = snapshot.observed.reference.as_ref() else {
            return Ok(None);
        };
        let Some(binding) = sample.binding.as_ref() else {
            return Ok(None);
        };
        let Some(value) = snapshot.observed.value.as_ref().and_then(encode_value) else {
            return Ok(None);
        };
        let release_digest = format_digest(&snapshot.release.sha256);
        let attempt_id = format!("{}:{}", snapshot.choice_id, snapshot.task_revision);
        let question_id = snapshot.choice_id.to_string();
        let task_id = snapshot.task_id.to_string();
        let revision = snapshot.task_revision.to_string();
        let candidates: Vec<_> = snapshot
            .candidates
            .iter()
            .enumerate()
            .filter_map(|(index, target)| {
                Some(json!({ "id": index.to_string(), "value": encode_value(target)? }))
            })
            .collect();
        if candidates.len() != snapshot.candidates.len() {
            return Ok(None);
        }
        let observation = json!({
            "id": sample.id, "source": binding.evidence_source, "sampledAtMs": sample.sampled_at_ms,
            "validUntilMs": sample.valid_until_ms, "value": value,
        });
        let request = json!({
            "version": VERSION, "attempt": {
                "id": attempt_id, "questionId": question_id, "taskId": task_id,
                "taskRevision": revision, "principal": snapshot.principal, "releaseDigest": release_digest,
                "clockEpoch": sample.clock_epoch, "object": snapshot.object,
                "capability": snapshot.entry, "deadlineMs": snapshot.deadline_ms,
                "prompt": snapshot.prompt, "candidates": candidates,
                "memories": self.memories,
            },
            "observation": observation,
        });
        send(channel.get_mut(), &request, self.frame_bytes)?;
        loop {
            match receive(&mut channel, self.frame_bytes)? {
                HostReply::Authorize => {
                    let allowed = still_current() && crate::now_ms() < snapshot.deadline_ms;
                    send(
                        channel.get_mut(),
                        &json!({ "allowed": allowed }),
                        self.frame_bytes,
                    )?;
                    if !allowed {
                        return Ok(None);
                    }
                }
                HostReply::Unavailable => return Ok(None),
                HostReply::Reply {
                    attempt_id: reply_id,
                    question_id: reply_question,
                    task_id: reply_task,
                    task_revision,
                    release_digest: reply_release,
                    suggestion,
                } => {
                    if reply_id != attempt_id
                        || reply_question != question_id
                        || reply_task != task_id
                        || task_revision != revision
                        || reply_release != release_digest
                    {
                        return Ok(None);
                    }
                    let (candidate, observations) = match suggestion {
                        Suggestion::Candidate {
                            candidate,
                            observations,
                        } => (candidate, observations),
                        Suggestion::Clarification { text } => {
                            return Ok(
                                (!text.trim().is_empty()).then_some(DecisionReply::Clarification)
                            );
                        }
                    };
                    if observations != [sample.id.as_str()] {
                        return Ok(None);
                    }
                    return Ok(candidate
                        .parse::<usize>()
                        .ok()
                        .filter(|index| index.to_string() == candidate)
                        .map(|candidate_index| {
                            DecisionReply::Selected(LocalSelection {
                                candidate_index,
                                evidence: sample.clone(),
                            })
                        }));
                }
            }
        }
    }
}

fn encode_value(value: &Value) -> Option<Json> {
    Some(match value.scalar? {
        Scalar::Boolean(value) => json!({ "encoding": "boolean", "value": value }),
        Scalar::SignedInteger(value) => {
            json!({ "encoding": "signed_integer", "value": value.to_string() })
        }
        Scalar::WalkTarget(target) => json!({
            "encoding": "walk_target",
            "value": {
                "forward_mm_per_s": target.forward_mm_per_s,
                "lateral_mm_per_s": target.lateral_mm_per_s,
                "yaw_mrad_per_s": target.yaw_mrad_per_s,
            },
        }),
    })
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum HostReply {
    Authorize,
    Unavailable,
    Reply {
        attempt_id: String,
        question_id: String,
        task_id: String,
        task_revision: String,
        release_digest: String,
        suggestion: Suggestion,
    },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Suggestion {
    Candidate {
        candidate: String,
        observations: Vec<String>,
    },
    Clarification {
        text: String,
    },
}

fn send(stream: &mut DeadlineStream, message: &Json, limit: usize) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    if bytes.len() >= limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "S2 request exceeds the frame limit",
        ));
    }
    bytes.push(b'\n');
    stream.write_all(&bytes)
}

fn receive(stream: &mut BufReader<DeadlineStream>, limit: usize) -> io::Result<HostReply> {
    let mut bytes = Vec::new();
    stream.take(limit as u64).read_until(b'\n', &mut bytes)?;
    if bytes.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "S2 reply is incomplete or exceeds the frame limit",
        ));
    }
    Ok(serde_json::from_slice(&bytes)?)
}
