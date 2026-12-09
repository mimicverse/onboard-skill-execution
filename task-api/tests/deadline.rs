// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

#![cfg(unix)]

use std::io::{self, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use onboard_task_api::client::{Client, ClientError};
use onboard_task_api::task::{TaskQuery, TaskRecord};
use onboard_task_api::wire::{self, Outcome, Reply, Request};
use rustix::event::{PollFd, PollFlags, Timespec, poll};

struct SocketPath(PathBuf);

impl SocketPath {
    fn bind() -> (Self, UnixListener) {
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let path = std::env::temp_dir().join(format!(
            "task-api-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let listener = UnixListener::bind(&path).unwrap();
        (Self(path), listener)
    }
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn an_expired_exchange_opens_no_connection() {
    let (path, listener) = SocketPath::bind();
    listener.set_nonblocking(true).unwrap();
    let client = Client::new_until(&path.0, Instant::now()).unwrap();

    assert!(matches!(
        client.query_task(TaskQuery::TaskId(1)),
        Err(ClientError::Transport(error)) if error.kind() == io::ErrorKind::TimedOut
    ));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[test]
#[cfg(target_os = "linux")]
fn a_full_backlog_returns_without_waiting_for_accept() {
    use std::sync::mpsc;

    let (path, listener) = SocketPath::bind();
    rustix::net::listen(&listener, 0).unwrap();
    let _queued = UnixStream::connect(&path.0).unwrap();
    let client = Client::new_until(&path.0, Instant::now() + Duration::from_secs(5)).unwrap();
    let (finished, result) = mpsc::channel();
    let caller = thread::spawn(move || {
        let _ = finished.send(client.query_task(TaskQuery::TaskId(1)));
    });

    let first = result.recv_timeout(Duration::from_secs(2));
    drop(listener);
    caller.join().unwrap();
    assert!(matches!(
        first.expect("the full backlog must not wait for accept"),
        Err(ClientError::Transport(error)) if error.kind() == io::ErrorKind::WouldBlock
    ));
}

#[test]
fn split_reply_shares_one_deadline_for_both_client_constructors() {
    let budget = Duration::from_millis(300);
    let delay = Duration::from_millis(180);

    for fixed in [false, true] {
        let (path, listener) = SocketPath::bind();
        let provider = thread::spawn(move || {
            let mut sockets = [PollFd::new(&listener, PollFlags::IN)];
            let guard = Timespec::try_from(Duration::from_secs(2)).unwrap();
            assert_eq!(poll(&mut sockets, Some(&guard)).unwrap(), 1);
            let (mut socket, _) = listener.accept().unwrap();
            let request: Request = wire::read_frame(&socket).unwrap();
            assert_eq!(request.version, wire::PROTOCOL_VERSION);
            let mut frame = Vec::new();
            wire::write_frame(
                &mut frame,
                &Reply {
                    outcome: Some(Outcome::TaskRecord(TaskRecord {
                        reason: "split reply".into(),
                        ..TaskRecord::default()
                    })),
                },
            )
            .unwrap();
            thread::sleep(delay);
            socket.write_all(&frame[..4]).unwrap();
            thread::sleep(delay);
            let _ = socket.write_all(&frame[4..]);
        });
        let client = if fixed {
            Client::new_until(&path.0, Instant::now() + budget)
        } else {
            Client::new(&path.0, budget)
        }
        .unwrap();
        let reply = client.query_task(TaskQuery::TaskId(1));
        provider.join().unwrap();
        assert!(matches!(
            reply,
            Err(ClientError::Transport(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
    }
}
