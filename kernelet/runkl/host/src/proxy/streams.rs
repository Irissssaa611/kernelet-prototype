// SPDX-License-Identifier: MPL-2.0

//! Independent stdin, stdout, stderr and terminal-size workers for one PID proxy.

use std::{
    fs::OpenOptions,
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    sync::mpsc::{self, SyncSender},
    thread,
    time::Duration,
};

use runkl_protocol::{self as wire, OutputReply, OutputStream};

use super::{Event, frames, send, worker};
use crate::unix;

/// Writes one output payload to the host, waiting for capacity.
/// A write error reaches the sink worker, which asks the agent to close that stream.
fn forward_output(fd: i32, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        // SAFETY: data covers exactly len() readable bytes for the duration of write.
        let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if written > 0 {
            data = &data[written as usize..];
            continue;
        }
        if written == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "host stream accepted zero bytes",
            ));
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                let mut p = libc::pollfd {
                    fd,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: p is a writable pollfd for this single descriptor.
                if unsafe { libc::poll(&mut p, 1, -1) } < 0
                    && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    return Err(io::Error::last_os_error());
                }
            }
            _ => return Err(err),
        }
    }
    Ok(())
}

/// Relays stdin and sends one end-of-input frame on host EOF or a closed PTY.
pub(super) fn forward_input(io: &mut UnixStream) -> io::Result<()> {
    let mut buf = [0u8; wire::MAX_PAYLOAD];
    loop {
        if !unix::readable(0, Duration::from_millis(200))? {
            continue;
        }
        // SAFETY: buf is writable for its full length and remains live through the read.
        let n = unsafe { libc::read(0, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            send(io, wire::STDIN, &buf[..n as usize])?;
            continue;
        }
        if n < 0 {
            let e = io::Error::last_os_error();
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) {
                continue;
            }
            if e.raw_os_error() != Some(libc::EIO) {
                return Err(e);
            }
        }
        return send(io, wire::STDIN_EOF, &[]);
    }
}

/// Monitors the terminal separately from stdin because a blocked write can last indefinitely.
pub(super) fn watch_size(tx: &SyncSender<Event>, explicit_size: bool) {
    let tx = tx.clone();
    thread::spawn(move || {
        let mut last = if explicit_size {
            unix::winsize(0).ok()
        } else {
            None
        };
        while let Ok(size) = unix::winsize(0) {
            if Some(size) != last {
                let payload = size.into_iter().flat_map(u16::to_be_bytes).collect();
                if tx.send(Event::Send(wire::RESIZE, payload)).is_err() {
                    break;
                }
                last = Some(size);
            }
            thread::sleep(Duration::from_millis(200));
        }
    });
}

/// A sink worker owns one host stdio endpoint and one credit on that stream.
/// The agent waits for the credit before reading another chunk from the same pipe.
fn output_sink(fd: RawFd, tag: u8, tx: &SyncSender<Event>) -> SyncSender<Vec<u8>> {
    let (writer, input) = mpsc::sync_channel::<Vec<u8>>(1);
    worker(tx, move |events| {
        // Reserve this stdio number after EOF so later opens cannot reuse it.
        let null = OpenOptions::new().write(true).open("/dev/null")?;
        for bytes in input {
            match forward_output(fd, &bytes) {
                Ok(()) => events
                    .send(Event::Send(wire::OUTPUT_ACK, vec![tag]))
                    .map_err(io::Error::other)?,
                Err(err) => {
                    if err.kind() != io::ErrorKind::BrokenPipe
                        && err.raw_os_error() != Some(libc::EIO)
                    {
                        let stream = if tag == wire::STDOUT {
                            "stdout"
                        } else {
                            "stderr"
                        };
                        events
                            .send(Event::StreamFault(stream, err.to_string()))
                            .map_err(io::Error::other)?;
                    }
                    let close = if tag == wire::STDOUT {
                        wire::CLOSE_STDOUT
                    } else {
                        wire::CLOSE_STDERR
                    };
                    events
                        .send(Event::Send(close, vec![]))
                        .map_err(io::Error::other)?;
                    break;
                }
            }
        }
        // SAFETY: the worker is the sole writer for this standard descriptor.
        unix::check(unsafe { libc::dup2(null.as_raw_fd(), fd) })?;
        Ok(())
    });
    writer
}

/// Demultiplexes guest output. A slow writer only withholds its own stream credit.
pub(super) fn outputs(stream: UnixStream, tx: &SyncSender<Event>) {
    let mut sinks = [
        Some(output_sink(1, wire::STDOUT, tx)),
        Some(output_sink(2, wire::STDERR, tx)),
    ];
    worker(tx, move |events| {
        let result = frames(stream, |tag, data| {
            match OutputReply::decode(tag, data)? {
                OutputReply::Data(stream, data) => {
                    let sink = &sinks[usize::from(stream == OutputStream::Stderr)];
                    sink.as_ref()
                        .ok_or_else(|| io::Error::other("output after stream EOF"))?
                        .try_send(data)
                        .map_err(io::Error::other)?;
                }
                OutputReply::Eof(stream) => {
                    sinks[usize::from(stream == OutputStream::Stderr)].take();
                }
                OutputReply::Finished => {
                    events.send(Event::Drained).map_err(io::Error::other)?;
                    return Ok(false);
                }
            }
            Ok(true)
        });
        if let Err(err) = result {
            let _ = events.send(Event::OutputClosed(err.to_string()));
        }
        Ok(())
    });
}
