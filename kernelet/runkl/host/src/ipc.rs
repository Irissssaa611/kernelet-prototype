// SPDX-License-Identifier: MPL-2.0

//! Local CLI-to-proxy requests bound to a single container instance.

use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fail;

/// Actions performed by the proxy in response to CLI and monitor requests.
#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(tag = "action")]
pub(crate) enum Action {
    #[serde(rename = "continueCreate")]
    ContinueCreate,
    #[serde(rename = "created")]
    CommitCreate,
    #[serde(rename = "start")]
    Start,
    #[serde(rename = "signal")]
    Signal { signal: i32 },
}

/// The token prevents a stale caller from targeting an ID's next occupant.
#[derive(Deserialize, Serialize)]
pub(crate) struct Command {
    pub token: String,
    #[serde(flatten)]
    pub action: Action,
}

/// Reads one length-prefixed JSON message, limiting its body to 16 KiB.
pub(crate) fn receive(stream: &mut UnixStream) -> io::Result<Value> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len > 16384 {
        return fail("oversized runtime message");
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body)?)
}

/// Writes a JSON message preceded by its four-byte, big-endian body length.
pub(crate) fn send(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let data = serde_json::to_vec(value)?;
    stream.write_all(&(data.len() as u32).to_be_bytes())?;
    stream.write_all(&data)
}

/// Reads a proxy reply and turns its reported error into an I/O error.
pub(crate) fn response(stream: &mut UnixStream) -> io::Result<Value> {
    let reply = receive(stream)?;
    if let Some(msg) = reply["error"].as_str() {
        if reply["rejected"] == true {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, msg.to_owned()));
        }
        return fail(msg);
    }
    Ok(reply)
}
