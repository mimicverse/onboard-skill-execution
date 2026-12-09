// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::time::{Duration, Instant};

use onboard_skill_execution_sdk::execution::{ExecutionQuery, Query};
use onboard_skill_execution_sdk::task::{QueryTask, TaskQuery};
use onboard_skill_execution_sdk::wire::{self, FailureCode, Operation, Outcome, Reply, Request};
use rusqlite::Connection;
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec, eventfd, poll};
use rustix::net::{SocketFlags, accept_with};

use crate::admission::failure;
use crate::decision::DecisionKind;
use crate::device::{DeviceReadback, cancel_needs_control};
use crate::local_io::DeadlineStream;
use crate::managed::Status;
use crate::{Access, Error, Result, Runtime, store};

#[derive(PartialEq, Eq)]
enum Wake {
    Lifecycle,
    WorkerFailed,
}

struct Lifecycle<'a> {
    stop: BorrowedFd<'a>,
    activation: Option<Activation<'a>>,
}

struct Activation<'a> {
    signal: &'a UnixStream,
    notify: &'a mut dyn FnMut(Status) -> io::Result<()>,
}

enum FrameState<'a> {
    Receiving {
        access: &'a Access,
        frame: wire::FrameReader,
    },
    Store {
        access: &'a Access,
        operation: Box<Operation>,
        reply_deadline_ms: u64,
    },
    Sending {
        frame: Vec<u8>,
        sent: usize,
    },
}

struct Peer<'a> {
    stream: DeadlineStream,
    state: FrameState<'a>,
}

impl FrameState<'_> {
    fn reply(outcome: Outcome) -> io::Result<Self> {
        let frame = wire::encode_frame(&public_reply(outcome))?;
        Ok(Self::Sending { frame, sent: 0 })
    }

    fn interest(&self) -> PollFlags {
        match self {
            Self::Receiving { .. } => PollFlags::IN,
            Self::Store { .. } => PollFlags::empty(),
            Self::Sending { .. } => PollFlags::OUT,
        }
    }
}

struct StoreWork<'a> {
    stream: DeadlineStream,
    access: &'a Access,
    operation: Operation,
    reply_deadline_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DeviceRead {
    Recorded,
    Provider,
    RecoverHandback(Option<u64>),
    CancelLocomotion,
}

struct StoreReply {
    device_read: DeviceRead,
    stream: DeadlineStream,
    outcome: Outcome,
    reply_deadline_ms: u64,
}

struct StoreWorker<'a, 'fd> {
    work: SyncSender<StoreWork<'a>>,
    replies: Receiver<StoreReply>,
    completed: &'fd OwnedFd,
}

struct DeviceQuery {
    device_read: DeviceRead,
    stream: DeadlineStream,
    readback: DeviceReadback,
    deadline_ms: u64,
    reply_deadline_ms: u64,
}

impl Runtime {
    /// Serves the local APIs on a listener owned by the Onboard assembly.
    pub fn serve(self, listener: UnixListener) -> Result<()> {
        listener.set_nonblocking(true)?;
        self.serve_with_workers(move |runtime, reader, worker_failed, queries, _| {
            runtime.serve_until_event(&listener, reader, worker_failed, None, queries)?;
            Ok(())
        })
    }

    pub(crate) fn serve_managed(
        self,
        listener: UnixListener,
        stop: &impl AsFd,
        activation: Option<&UnixStream>,
        drain_timeout: Duration,
        mut notify: impl FnMut(Status) -> io::Result<()>,
    ) -> Result<()> {
        listener.set_nonblocking(true)?;
        let completed = eventfd(0, EventfdFlags::CLOEXEC).map_err(io::Error::from)?;
        self.serve_with_workers(move |runtime, reader, worker_failed, queries, entries| {
            let generation = runtime
                .store
                .lock()
                .map_err(|_| Error::Poisoned)?
                .generation;
            notify(if activation.is_some() {
                Status::Prepared { generation }
            } else {
                Status::Ready { generation }
            })?;
            if runtime.serve_until_event(
                &listener,
                reader,
                worker_failed,
                Some(Lifecycle {
                    stop: stop.as_fd(),
                    activation: activation.map(|signal| Activation {
                        signal,
                        notify: &mut notify,
                    }),
                }),
                queries,
            )? == Wake::WorkerFailed
            {
                return Ok(());
            }
            let deadline = Instant::now()
                .checked_add(drain_timeout)
                .ok_or_else(|| Error::config("drain timeout is out of range"))?;
            let active_device = {
                let mut guard = runtime.store.lock().map_err(|_| Error::Poisoned)?;
                let original = runtime.deadline_transaction(&mut guard, |tx, _| {
                    store::begin_managed_drain(tx, entries)
                })?;
                // Leave the configured local finalization window for the Store
                // commit after the last provider read has stopped.
                let now_ms = crate::now_ms();
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .saturating_sub(Duration::from_millis(runtime.limits.finalization_bound_ms));
                let cutoff_ms =
                    now_ms.saturating_add(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
                guard.limit_settlement(cutoff_ms);
                guard.revoke_stale_device_lookup(crate::now_ms())?;
                guard.revoke_decision();
                guard.revoke_device_queries();
                runtime.changed.notify_all();
                guard
                    .live
                    .live_locomotion
                    .as_ref()
                    .map(|owner| owner.execution_id)
                    .or(original)
            };
            let notification = notify(Status::Draining);
            std::thread::scope(|scope| {
                let drain = scope.spawn(|| {
                    let result = runtime.drain(deadline, active_device);
                    rustix::io::write(&completed, &1_u64.to_ne_bytes()).map_err(io::Error::from)?;
                    result
                });
                let served = runtime.serve_until_event(
                    &listener,
                    reader,
                    worker_failed,
                    Some(Lifecycle {
                        stop: completed.as_fd(),
                        activation: None,
                    }),
                    &[],
                );
                let drained = drain.join().map_err(|_| Error::WorkerPanic)?;
                served?;
                drained?;
                Ok(notification?)
            })
        })
    }

    fn serve_with_workers(
        self,
        serve: impl FnOnce(
            &Self,
            &mut Connection,
            &OwnedFd,
            &[SyncSender<DeviceQuery>],
            Option<&str>,
        ) -> Result<()>,
    ) -> Result<()> {
        let mut reader = store::open_task_reader(&self.database_path)?;
        let runtime = Arc::new(self);
        let worker_failed = eventfd(0, EventfdFlags::CLOEXEC).map_err(io::Error::from)?;
        let device_entries = runtime
            .catalog
            .entries
            .iter()
            .filter(|(_, entry)| entry.uses_robot_control())
            .map(|(id, _)| serde_json::Value::String(id.clone()))
            .collect::<Vec<_>>();
        let device_entries = (!device_entries.is_empty())
            .then(|| serde_json::Value::Array(device_entries).to_string());
        let device_entries = device_entries.as_deref();
        let concurrency = runtime
            .robot_control
            .as_ref()
            .map_or(0, |control| control.readback.concurrency.get());
        let (queries, pending_queries): (Vec<_>, Vec<_>) =
            (0..concurrency).map(|_| sync_channel(0)).unzip();
        std::thread::scope(|scope| {
            let timer = scope.spawn(|| run_worker(&worker_failed, || runtime.finalize_deadlines()));
            let execution = scope.spawn(|| {
                run_worker(&worker_failed, || {
                    runtime.run_executions(device_entries, false)
                })
            });
            let devices = device_entries.map(|entries| {
                scope.spawn(|| {
                    run_worker(&worker_failed, || {
                        runtime.run_executions(Some(entries), true)
                    })
                })
            });
            let decisions = [DecisionKind::Local, DecisionKind::S2].map(|kind| {
                runtime
                    .task_methods
                    .values()
                    .filter_map(|method| method.decision.as_ref())
                    .any(|provider| provider.kind() == kind)
                    .then(|| {
                        let (runtime, worker_failed) = (&runtime, &worker_failed);
                        scope.spawn(move || {
                            run_worker(worker_failed, || runtime.run_decisions(kind))
                        })
                    })
            });
            let device_queries = pending_queries
                .into_iter()
                .enumerate()
                .map(|(worker, pending)| {
                    let (runtime, failed) = (&runtime, &worker_failed);
                    scope.spawn(move || {
                        run_worker(failed, || runtime.run_device_queries(worker, pending))
                    })
                })
                .collect::<Vec<_>>();
            let served = serve(
                &runtime,
                &mut reader,
                &worker_failed,
                &queries,
                device_entries,
            );
            runtime.stop_workers();
            drop(queries);
            served?;
            timer.join().map_err(|_| Error::WorkerPanic)??;
            execution.join().map_err(|_| Error::WorkerPanic)??;
            if let Some(devices) = devices {
                devices.join().map_err(|_| Error::WorkerPanic)??;
            }
            for decision in decisions.into_iter().flatten() {
                decision.join().map_err(|_| Error::WorkerPanic)??;
            }
            for query in device_queries {
                query.join().map_err(|_| Error::WorkerPanic)??;
            }
            Ok(())
        })
    }

    fn stop_workers(&self) {
        let mut guard = self.store.lock().unwrap_or_else(|error| error.into_inner());
        self.stopping.store(true, Ordering::Release);
        guard.revoke_decision();
        guard.revoke_device_lookups();
        self.changed.notify_all();
    }

    fn serve_until_event(
        &self,
        listener: &UnixListener,
        reader: &mut Connection,
        worker_failed: &OwnedFd,
        lifecycle: Option<Lifecycle<'_>>,
        queries: &[SyncSender<DeviceQuery>],
    ) -> Result<Wake> {
        let completed = eventfd(0, EventfdFlags::CLOEXEC).map_err(io::Error::from)?;
        // The loop assigns at most one request until its completion is consumed.
        // A submitted request keeps its connection seat while the worker owns it.
        let (work, incoming) = sync_channel::<StoreWork<'_>>(1);
        let (outgoing, replies) = sync_channel(1);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                run_worker(worker_failed, || {
                    for StoreWork {
                        stream,
                        access,
                        operation,
                        reply_deadline_ms,
                    } in incoming
                    {
                        let device_read = match &operation {
                            Operation::RecoverHandback(request) => {
                                DeviceRead::RecoverHandback(request.after_cancel_release)
                            }
                            Operation::CancelLocomotion(_) => DeviceRead::CancelLocomotion,
                            Operation::Query(Query {
                                query: Some(ExecutionQuery::ControlReceipts(_)),
                            }) => DeviceRead::Provider,
                            _ => DeviceRead::Recorded,
                        };
                        let result = if stream.remaining().is_ok() {
                            outcome_or_failure(self.handle(access, operation))
                        } else {
                            failure(FailureCode::Unavailable, "request I/O deadline reached")
                        };
                        if outgoing
                            .send(StoreReply {
                                device_read,
                                stream,
                                outcome: result,
                                reply_deadline_ms,
                            })
                            .is_err()
                        {
                            break;
                        }
                        rustix::io::write(&completed, &1_u64.to_ne_bytes())
                            .map_err(io::Error::from)?;
                    }
                    Ok(())
                })
            });
            let served = self.serve_api(
                listener,
                reader,
                worker_failed,
                lifecycle,
                queries,
                StoreWorker {
                    work,
                    replies,
                    completed: &completed,
                },
            );
            worker.join().map_err(|_| Error::WorkerPanic)??;
            served
        })
    }

    fn serve_api<'a>(
        &'a self,
        listener: &UnixListener,
        reader: &mut Connection,
        worker_failed: &OwnedFd,
        mut lifecycle: Option<Lifecycle<'_>>,
        queries: &[SyncSender<DeviceQuery>],
        store_worker: StoreWorker<'a, '_>,
    ) -> Result<Wake> {
        const SLOT_WORKER_FAILED: usize = 0;
        const SLOT_LISTENER: usize = 1;
        const SLOT_STORE_COMPLETED: usize = 2;

        let mut store_busy = false;
        let capacity = self.limits.max_api_connections.get();
        let mut peers = VecDeque::<Peer<'_>>::new();
        let mut ready = Vec::new();
        loop {
            let now = Instant::now();
            peers.retain(|peer| peer.stream.deadline() > now);
            let mut fds = Vec::with_capacity(peers.len() + 5);
            fds.push(PollFd::new(worker_failed, PollFlags::IN));
            fds.push(PollFd::new(listener, PollFlags::IN));
            fds.push(PollFd::new(store_worker.completed, PollFlags::IN));
            let mut stop_slot = None;
            let mut activation_slot = None;
            if let Some(lifecycle) = &lifecycle {
                stop_slot = Some(fds.len());
                fds.push(PollFd::from_borrowed_fd(lifecycle.stop, PollFlags::IN));
                if let Some(activation) = &lifecycle.activation {
                    activation_slot = Some(fds.len());
                    fds.push(PollFd::new(activation.signal, PollFlags::IN));
                }
            }
            let first_peer = fds.len();
            let mut deadline = None;
            for peer in &peers {
                let expires = peer.stream.deadline();
                deadline =
                    Some(deadline.map_or(expires, |earliest: Instant| earliest.min(expires)));
                fds.push(PollFd::new(peer.stream.socket(), peer.state.interest()));
            }
            let timeout = deadline
                .map(|time| {
                    Timespec::try_from(time.saturating_duration_since(Instant::now()))
                        .map_err(io::Error::other)
                })
                .transpose()?;
            match poll(&mut fds, timeout.as_ref()) {
                Err(rustix::io::Errno::INTR) => continue,
                result => result.map_err(io::Error::from)?,
            };
            if woke(fds[SLOT_WORKER_FAILED].revents())? {
                self.stop_workers();
                return Ok(Wake::WorkerFailed);
            }
            if stop_slot.is_some_and(|slot| woke(fds[slot].revents()).unwrap_or(false))
                || stop_slot.is_some_and(|slot| {
                    fds[slot]
                        .revents()
                        .intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL)
                })
            {
                if let Some(slot) = stop_slot {
                    woke(fds[slot].revents())?;
                }
                return Ok(Wake::Lifecycle);
            }
            if let Some(slot) = activation_slot
                && let Some(lifecycle) = lifecycle.as_mut()
                && let Some(activation) = lifecycle.activation.as_mut()
                && woke(fds[slot].revents())?
            {
                activation.signal.read_exact(&mut [0])?;
                let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
                let generation = guard.generation;
                let opened =
                    self.deadline_transaction(&mut guard, |tx, _| store::activate_admissions(tx))?;
                drop(guard);
                if opened {
                    (activation.notify)(Status::Activated { generation })?;
                }
                lifecycle.activation = None;
            }
            let store_completed = woke(fds[SLOT_STORE_COMPLETED].revents())?;
            let listener_events = fds[SLOT_LISTENER].revents();
            if listener_events.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                return Err(io::Error::other("runtime API listener failed").into());
            }

            ready.clear();
            ready.extend(fds[first_peer..].iter().map(|fd| !fd.revents().is_empty()));
            drop(fds);
            for &has_event in &ready {
                let peer = peers.pop_front().expect("poll covers each peer once");
                if !has_event {
                    peers.push_back(peer);
                } else if let Ok(Some(peer)) = self.advance_peer(peer, reader, queries) {
                    peers.push_back(peer);
                }
            }
            if store_completed {
                let mut counter = [0; 8];
                rustix::io::read(store_worker.completed, &mut counter).map_err(io::Error::from)?;
                let StoreReply {
                    device_read,
                    stream,
                    outcome,
                    reply_deadline_ms,
                } = store_worker.replies.try_recv().map_err(io::Error::other)?;
                store_busy = false;
                if stream.remaining().is_ok()
                    && let Ok(Some(peer)) =
                        self.reply_peer(stream, outcome, reply_deadline_ms, queries, device_read)
                {
                    peers.push_back(peer);
                }
            }
            // A request waiting for the Store remains in its existing peer.
            if !store_busy
                && let Some(index) = peers
                    .iter()
                    .position(|peer| matches!(peer.state, FrameState::Store { .. }))
            {
                let Peer { stream, state } = peers.remove(index).expect("selected peer exists");
                if let FrameState::Store {
                    access,
                    operation,
                    reply_deadline_ms,
                } = state
                {
                    store_worker
                        .work
                        .try_send(StoreWork {
                            stream,
                            access,
                            operation: *operation,
                            reply_deadline_ms,
                        })
                        .map_err(|_| io::Error::other("store worker is unavailable"))?;
                    store_busy = true;
                }
            }
            if listener_events.contains(PollFlags::IN) {
                // Keep only accepted peer I/O here. Surplus connections get no
                // admission or in-process queue.
                let free = capacity - peers.len() - usize::from(store_busy);
                for _ in 0..free.max(1) {
                    match accept_with(listener, SocketFlags::CLOEXEC | SocketFlags::NONBLOCK) {
                        Ok(socket) if free > 0 => {
                            if let Ok(peer) = self.add_peer(UnixStream::from(socket)) {
                                peers.push_back(peer);
                            }
                        }
                        Ok(_)
                        | Err(
                            rustix::io::Errno::AGAIN
                            | rustix::io::Errno::INTR
                            | rustix::io::Errno::CONNABORTED,
                        ) => break,
                        Err(error) => return Err(io::Error::from(error).into()),
                    }
                }
            }
        }
    }

    fn add_peer(&self, socket: UnixStream) -> io::Result<Peer<'_>> {
        let stream = DeadlineStream::new(socket, self.limits.io_timeout);
        let credentials = rustix::net::sockopt::socket_peercred(stream.socket())?;
        let state = match self.principals.get(&credentials.uid.as_raw()) {
            Some(access) => FrameState::Receiving {
                access,
                frame: wire::FrameReader::default(),
            },
            None => FrameState::reply(failure(
                FailureCode::Forbidden,
                "peer is not a configured principal",
            ))?,
        };
        Ok(Peer { stream, state })
    }

    fn advance_peer<'a>(
        &self,
        mut peer: Peer<'a>,
        reader: &mut Connection,
        queries: &[SyncSender<DeviceQuery>],
    ) -> io::Result<Option<Peer<'a>>> {
        peer.stream.remaining()?;
        match &mut peer.state {
            FrameState::Receiving { access, frame } => {
                let request = match frame.read::<Request>(peer.stream.socket()) {
                    Ok(request) => Some(request),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(Some(peer));
                    }
                    Err(_) => None,
                };
                let received = crate::now_ms();
                let remaining_ms =
                    u64::try_from(peer.stream.remaining()?.as_millis()).unwrap_or(u64::MAX);
                let reply_deadline_ms = received.saturating_add(remaining_ms);
                let outcome = match request {
                    Some(request) => match checked_operation(request) {
                        Some(operation) => {
                            let immediate = match &operation {
                                Operation::QueryTask(QueryTask {
                                    query: Some(TaskQuery::TaskId(id)),
                                }) if *id <= i64::MAX as u64 => {
                                    self.read_task_id(reader, access, *id)
                                }
                                Operation::QueryTask(QueryTask {
                                    query: Some(TaskQuery::AdmissionStatus(())),
                                }) => self.read_admission(reader).map(Some),
                                _ => Ok(None),
                            };
                            if let Some(outcome) = immediate
                                .unwrap_or_else(|error| Some(outcome_or_failure(Err(error))))
                            {
                                return self.reply_peer(
                                    peer.stream,
                                    outcome,
                                    reply_deadline_ms,
                                    queries,
                                    DeviceRead::Recorded,
                                );
                            }
                            peer.state = FrameState::Store {
                                access,
                                operation: Box::new(operation),
                                reply_deadline_ms,
                            };
                            return Ok(Some(peer));
                        }
                        None => failure(
                            FailureCode::ProtocolMismatch,
                            "interface or protocol version is incompatible",
                        ),
                    },
                    None => failure(
                        FailureCode::ProtocolMismatch,
                        "request is not a supported frame",
                    ),
                };
                self.reply_peer(
                    peer.stream,
                    outcome,
                    reply_deadline_ms,
                    queries,
                    DeviceRead::Recorded,
                )
            }
            FrameState::Store { .. } => Ok(None),
            FrameState::Sending { .. } => send_peer(peer),
        }
    }

    fn reply_peer<'a>(
        &self,
        mut stream: DeadlineStream,
        outcome: Outcome,
        reply_deadline_ms: u64,
        queries: &[SyncSender<DeviceQuery>],
        device_read: DeviceRead,
    ) -> io::Result<Option<Peer<'a>>> {
        let outcome = match (&self.robot_control, outcome) {
            (_, Outcome::Device(action))
                if device_read == DeviceRead::CancelLocomotion
                    && !cancel_needs_control(&action) =>
            {
                Outcome::Device(action)
            }
            (Some(control), Outcome::Device(action)) if !queries.is_empty() => {
                let readback = DeviceReadback::new(action);
                if device_read == DeviceRead::Recorded && !readback.needs_refresh() {
                    Outcome::Device(readback.action)
                } else {
                    stream.remaining()?;
                    let deadline_ms =
                        reply_deadline_ms.saturating_sub(control.readback.reply_reserve_ms.get());
                    match dispatch_readback(
                        queries,
                        DeviceQuery {
                            device_read,
                            stream,
                            readback,
                            deadline_ms,
                            reply_deadline_ms,
                        },
                    ) {
                        Ok(()) => return Ok(None),
                        Err(socket) => stream = socket,
                    }
                    failure(
                        FailureCode::CapacityUnavailable,
                        "all device readback workers are busy",
                    )
                }
            }
            (_, Outcome::Device(_))
                if matches!(
                    device_read,
                    DeviceRead::Provider | DeviceRead::CancelLocomotion
                ) =>
            {
                failure(
                    FailureCode::Unavailable,
                    "the Control readback endpoint is unavailable",
                )
            }
            (_, outcome) => outcome,
        };
        send_peer(Peer {
            stream,
            state: FrameState::reply(outcome)?,
        })
    }

    fn run_device_queries(&self, worker: usize, queries: Receiver<DeviceQuery>) -> Result<()> {
        let owner = store::DeviceLookupOwner::Query(worker);
        for DeviceQuery {
            device_read,
            stream,
            readback,
            deadline_ms,
            reply_deadline_ms,
        } in queries
        {
            let mut continuation = None;
            let outcome = outcome_or_failure(match device_read {
                DeviceRead::RecoverHandback(after_cancel_release) => self.recover_handback(
                    readback,
                    crate::device::RecoveryRequest::Explicit(after_cancel_release),
                    deadline_ms,
                    worker,
                ),
                DeviceRead::CancelLocomotion => {
                    self.cancel_locomotion(readback, deadline_ms, worker, &mut continuation)
                }
                DeviceRead::Recorded => self
                    .read_device(readback, deadline_ms, worker)
                    .map(Outcome::Device),
                DeviceRead::Provider => self.read_control_receipts(readback, deadline_ms, worker),
            });
            let registered = self
                .register_device_lookup(owner, stream.socket(), reply_deadline_ms, None, None)?
                .is_some();
            if !registered || stream.socket().set_nonblocking(false).is_ok() {
                respond(stream, outcome);
            }
            if registered {
                self.finish_device_lookup(owner)?;
            }
            if let Some(readback) = continuation
                && let Err(error) =
                    self.continue_explicit_cancel(readback, reply_deadline_ms, worker)
            {
                eprintln!("explicit Cancel continuation failed: {error}");
            }
        }
        Ok(())
    }

    fn drain(&self, deadline: Instant, active_device: Option<u64>) -> Result<()> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        while !self.stopping.load(Ordering::Acquire) {
            if guard.finish_managed_drain(deadline, active_device)? {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(Error::DrainTimedOut);
            }
            let (next, wait) = self
                .changed
                .wait_timeout(guard, remaining)
                .map_err(|_| Error::Poisoned)?;
            if wait.timed_out() {
                return Err(Error::DrainTimedOut);
            }
            guard = next;
        }
        Ok(())
    }

    fn finalize_deadlines(&self) -> Result<()> {
        let mut guard = self.store.lock().map_err(|_| Error::Poisoned)?;
        let mut requests = store::RequestExpiry::default();
        while !self.stopping.load(Ordering::Acquire) {
            if let Some(query_until) = guard.live.request_expiry_revisit.take() {
                requests.rewind_to(query_until)?;
            }
            let now = crate::now_ms();
            let work_deadline = store::next_deadline(&guard.connection)?;
            let lookup_deadline = guard.device_lookup_deadline();
            let request_expiration =
                store::next_request_expiration(&guard.connection, &self.clock_epoch, &requests)?;
            let deadline = [work_deadline, lookup_deadline, request_expiration]
                .into_iter()
                .flatten()
                .min();
            match deadline {
                Some(deadline) if deadline <= now => {
                    if work_deadline.is_some_and(|deadline| deadline <= now) {
                        self.deadline_transaction(&mut guard, |_, _| Ok(()))?;
                    } else if lookup_deadline.is_some_and(|deadline| deadline <= now) {
                        guard.revoke_stale_device_lookup(now)?;
                    } else {
                        let tx = guard.transaction()?;
                        store::prune_next_request(&tx, &self.clock_epoch, &mut requests, now)?;
                        tx.commit()?;
                    }
                    // Give the normal query and execution paths a commit boundary
                    // before starting another reclamation batch.
                    drop(guard);
                    guard = self.store.lock().map_err(|_| Error::Poisoned)?;
                }
                Some(deadline) => {
                    guard = self
                        .changed
                        .wait_timeout(guard, std::time::Duration::from_millis(deadline - now))
                        .map_err(|_| Error::Poisoned)?
                        .0;
                }
                None => guard = self.changed.wait(guard).map_err(|_| Error::Poisoned)?,
            }
        }
        Ok(())
    }
}

fn send_peer(mut peer: Peer<'_>) -> io::Result<Option<Peer<'_>>> {
    let FrameState::Sending { frame, sent } = &mut peer.state else {
        unreachable!("peer has a reply")
    };
    peer.stream.remaining()?;
    match peer.stream.socket().write(&frame[*sent..]) {
        Ok(0) => Ok(None),
        Ok(written) => {
            *sent += written;
            Ok((*sent != frame.len()).then_some(peer))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(Some(peer))
        }
        Err(error) => Err(error),
    }
}

fn woke(events: PollFlags) -> io::Result<bool> {
    if events.intersects(PollFlags::ERR | PollFlags::NVAL) {
        return Err(io::Error::other("runtime lifecycle descriptor failed"));
    }
    Ok(events.intersects(PollFlags::IN | PollFlags::HUP))
}

fn outcome_or_failure(result: Result<Outcome>) -> Outcome {
    result.unwrap_or_else(|error| {
        eprintln!("skill execution request failed: {error}");
        failure(
            FailureCode::Unavailable,
            "runtime could not establish the request disposition",
        )
    })
}

fn public_reply(mut outcome: Outcome) -> Reply {
    let device = match &mut outcome {
        Outcome::Device(action) => Some(action),
        Outcome::ExecutionRecord(record) => record.device.as_mut(),
        _ => None,
    };
    if let Some(device) = device {
        // The ledger retains every attempt. Replies expose one receipt at a time.
        device.cancel_recovery_history.clear();
    }
    Reply {
        outcome: Some(outcome),
    }
}

fn respond(stream: impl Write, outcome: Outcome) {
    let _ = wire::write_frame(stream, &public_reply(outcome));
}

fn dispatch_readback(
    workers: &[SyncSender<DeviceQuery>],
    mut query: DeviceQuery,
) -> std::result::Result<(), DeadlineStream> {
    for worker in workers {
        query = match worker.try_send(query) {
            Ok(()) => return Ok(()),
            Err(TrySendError::Full(query) | TrySendError::Disconnected(query)) => query,
        };
    }
    Err(query.stream)
}

fn run_worker(worker_failed: &OwnedFd, work: impl FnOnce() -> Result<()>) -> Result<()> {
    let result = catch_unwind(AssertUnwindSafe(work)).unwrap_or(Err(Error::WorkerPanic));
    if result.is_err() {
        rustix::io::write(worker_failed, &1_u64.to_ne_bytes()).map_err(io::Error::from)?;
    }
    result
}

fn checked_operation(request: Request) -> Option<Operation> {
    let operation = request.operation?;
    if request.interface != operation.interface() as i32
        || request.envelope_version != wire::QUERY_ENVELOPE_VERSION
        || (request.version != wire::PROTOCOL_VERSION
            && !matches!(
                operation,
                Operation::Query(Query {
                    query: Some(ExecutionQuery::Request(_)),
                }) | Operation::QueryTask(QueryTask {
                    query: Some(TaskQuery::Submission(_) | TaskQuery::TaskOperation(_)),
                })
            ))
    {
        return None;
    }
    Some(operation)
}

#[cfg(test)]
mod tests {
    use super::*;
    use onboard_skill_execution_sdk::execution::DeviceAction;

    #[test]
    fn expired_lookup_does_not_send_a_reply() {
        let (socket, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        socket.set_nonblocking(true).unwrap();
        let writer = DeadlineStream::until(socket, Instant::now());
        respond(writer, Outcome::Device(DeviceAction::default()));
        assert_eq!(
            wire::read_frame::<Reply>(peer).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }

    #[test]
    fn a_saturated_lookup_returns_a_complete_capacity_reply_for_a_large_snapshot() {
        let (socket, peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        rustix::net::sockopt::set_socket_send_buffer_size(&socket, 4096).unwrap();
        let readback = DeviceReadback::new(DeviceAction {
            run_binding: "b".repeat(128 * 1024),
            ..DeviceAction::default()
        });
        let (worker, _busy) = sync_channel(0);
        let stream = dispatch_readback(
            &[worker],
            DeviceQuery {
                device_read: DeviceRead::Recorded,
                stream: DeadlineStream::new(socket, Duration::from_secs(1)),
                readback,
                deadline_ms: 0,
                reply_deadline_ms: 0,
            },
        )
        .expect_err("no workers accepted the request");
        respond(
            stream,
            failure(
                FailureCode::CapacityUnavailable,
                "all device readback workers are busy",
            ),
        );
        assert!(matches!(
            wire::read_frame::<Reply>(peer).unwrap().outcome,
            Some(Outcome::Failure(failure)) if failure.code() == FailureCode::CapacityUnavailable
        ));
    }
}
