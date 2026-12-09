// SPDX-FileCopyrightText: 2026 mimicverse.ai
// SPDX-License-Identifier: GPL-3.0-only

use std::io;
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub(crate) use onboard_skill_execution_sdk::client::DeadlineStream;
use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType, connect, socket_with};

pub(crate) fn connect_local(address: &SocketAddrUnix) -> io::Result<UnixStream> {
    let socket = UnixStream::from(socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )?);
    connect(&socket, address)?;
    socket.set_nonblocking(false)?;
    Ok(socket)
}

pub(crate) fn connect_bounded(
    address: &SocketAddrUnix,
    timeout: Duration,
) -> io::Result<UnixStream> {
    let socket = connect_local(address)?;
    socket.set_read_timeout(Some(timeout))?;
    socket.set_write_timeout(Some(timeout))?;
    Ok(socket)
}
