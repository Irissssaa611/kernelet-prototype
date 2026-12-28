// SPDX-License-Identifier: MPL-2.0

//! Frames shared by the guest agent and the host PID proxy.
//!
//! Each frame starts with a one-byte tag and a four-byte big-endian payload length.
//! The control stream carries lifecycle, keepalive, resize and output-credit messages.
//! The I/O stream carries workload bytes and EOF markers in stream order.
//! A proxy collecting the final output waits for both [`EXIT`] and [`OUTPUT_EOF`].
//! Receivers check that each decoded tag and payload are valid in their current state.

pub mod memory;
pub mod spec;

use std::io;

/// Proxy request to run start hooks and release the prepared child. Empty payload.
pub const START: u8 = 1;
/// Proxy request carrying the signal number as a big-endian `i32`.
pub const SIGNAL: u8 = 2;
/// Proxy keepalive challenge carrying a four-byte sequence number.
pub const PING: u8 = 3;

/// Agent notification that the prepared child is waiting for start. Empty payload.
pub const READY: u8 = 4;
/// Start acknowledgement with an empty payload.
/// The child sends it before exec.
/// PID 1 forwards it on clean gate EOF.
pub const STARTED: u8 = 5;
/// Agent report carrying the child's raw wait status as a big-endian `i32`.
pub const EXIT: u8 = 6;
/// Agent diagnostic containing the error message as bytes.
pub const ERROR: u8 = 7;
/// Agent reply echoing the four bytes of a [`PING`].
pub const PONG: u8 = 8;
/// Agent acknowledgement of a successful signal request. Empty payload.
pub const SIGNALLED: u8 = 9;

/// Proxy data for guest stdin or the guest terminal.
pub const STDIN: u8 = 10;
/// Proxy notification that host stdin reached EOF. Empty payload.
pub const STDIN_EOF: u8 = 11;
/// Bytes read from guest stdout or the merged terminal output.
pub const STDOUT: u8 = 12;
/// Bytes read from the separate stderr pipe for a nonterminal workload.
pub const STDERR: u8 = 13;
/// Terminal dimensions as big-endian `u16` rows, columns, pixel width and pixel height.
pub const RESIZE: u8 = 14;

/// Agent notification following the last workload output on the I/O stream. Empty payload.
pub const OUTPUT_EOF: u8 = 15;
/// Guest notification that stdout reached EOF, after the last stdout frame.
pub const STDOUT_EOF: u8 = 16;
/// Guest notification that its separate stderr pipe reached EOF.
pub const STDERR_EOF: u8 = 17;

/// Proxy request to close the guest stdout reader after a downstream pipe closes.
pub const CLOSE_STDOUT: u8 = 18;
/// Proxy request to close the guest stderr reader after a downstream pipe closes.
pub const CLOSE_STDERR: u8 = 19;
/// Proxy credit for the next data frame on the indicated output (one tag byte).
pub const OUTPUT_ACK: u8 = 20;

/// Agent reply to a failed signal request, carrying its diagnostic.
pub const SIGNAL_ERROR: u8 = 21;
/// The guest workload closed its stdin reader before host EOF.
pub const STDIN_CLOSED: u8 = 22;

/// The sandbox mount tree is prepared and PID 1 is waiting outside the workload root.
pub const MOUNTS_READY: u8 = 23;
/// The host finished creation hooks and permits workload setup to continue.
pub const CONTINUE_CREATE: u8 = 24;

/// Maximum payload in one frame, excluding its five-byte header.
pub const MAX_PAYLOAD: usize = 4096;
const HEADER: usize = 5;

/// Builds one frame for transmission on a byte stream.
///
/// Returns [`io::ErrorKind::InvalidInput`] for an unknown tag, incorrect payload shape or oversized payload.
pub fn encode(tag: u8, payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut frame = Vec::new();
    encode_into(&mut frame, tag, payload)?;
    Ok(frame)
}

/// Appends one complete frame directly to the transport's existing send buffer.
/// An invalid tag, length or stream selector leaves the buffer unchanged.
pub fn encode_into(frame: &mut Vec<u8>, tag: u8, payload: &[u8]) -> io::Result<()> {
    if !valid_shape(tag, payload) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid frame tag or payload",
        ));
    }

    frame.reserve(HEADER + payload.len());
    frame.push(tag);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(payload);
    Ok(())
}

/// Removes the first complete frame, leaving subsequent bytes for the next call.
///
/// An incomplete header or body yields `Ok(None)` and preserves the buffer.
/// An oversized declared length yields [`io::ErrorKind::InvalidData`] as soon as
/// the header is available.
///
/// ```
/// use runkl_protocol::{decode, encode, STDOUT};
///
/// let frame = encode(STDOUT, b"hello")?;
/// let mut bytes = frame[..5].to_vec();
/// assert_eq!(decode(&mut bytes)?, None);
/// bytes.extend_from_slice(&frame[5..]);
/// assert_eq!(decode(&mut bytes)?, Some((STDOUT, b"hello".to_vec())));
/// assert!(bytes.is_empty());
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn decode(buf: &mut Vec<u8>) -> io::Result<Option<(u8, Vec<u8>)>> {
    if buf.len() < HEADER {
        return Ok(None);
    }
    let size = u32::from_be_bytes(buf[1..HEADER].try_into().unwrap()) as usize;
    if size > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized frame",
        ));
    }
    if buf.len() < HEADER + size {
        return Ok(None);
    }
    if !valid_shape(buf[0], &buf[HEADER..HEADER + size]) {
        return Err(invalid_frame("invalid frame tag or payload"));
    }

    let message = (buf[0], buf[HEADER..HEADER + size].to_vec());
    buf.drain(..HEADER + size);
    Ok(Some(message))
}

/// Checks tag and payload shape before emitting or consuming an entire frame.
fn valid_shape(tag: u8, bytes: &[u8]) -> bool {
    match tag {
        START | READY | STARTED | SIGNALLED | STDIN_EOF | STDOUT_EOF | STDERR_EOF | OUTPUT_EOF
        | CLOSE_STDOUT | CLOSE_STDERR | STDIN_CLOSED | MOUNTS_READY | CONTINUE_CREATE => {
            bytes.is_empty()
        }
        SIGNAL | PING | EXIT | PONG => bytes.len() == 4,
        RESIZE => bytes.len() == 8,
        OUTPUT_ACK => matches!(bytes, [STDOUT] | [STDERR]),
        STDIN | STDOUT | STDERR | ERROR | SIGNAL_ERROR => bytes.len() <= MAX_PAYLOAD,
        _ => false,
    }
}

/// The two independently flow-controlled output streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputStream {
    /// Workload stdout or the merged output of a guest PTY.
    Stdout,
    /// The separate stderr pipe of a nonterminal workload.
    Stderr,
}

impl OutputStream {
    /// Return the stream byte used in data and output-credit frames.
    pub fn tag(self) -> u8 {
        match self {
            Self::Stdout => STDOUT,
            Self::Stderr => STDERR,
        }
    }

    /// Returns the end-of-stream tag paired with this stream's data tag.
    pub fn eof_tag(self) -> u8 {
        match self {
            Self::Stdout => STDOUT_EOF,
            Self::Stderr => STDERR_EOF,
        }
    }
}

/// Lifecycle, terminal and output-flow requests sent to PID 1 on the control channel.
#[derive(Debug, Eq, PartialEq)]
pub enum ControlRequest {
    /// Run the configured guest start hooks and release the prepared workload.
    Start,
    /// Let PID 1 enter the workload root after host creation hooks complete.
    ContinueCreate,
    /// Deliver this Linux signal number to the workload.
    Signal(i32),
    /// Request a keepalive reply carrying the same sequence number.
    Ping(u32),
    /// Rows, columns, pixel width and pixel height in that order.
    Resize([u16; 4]),
    /// Stop forwarding this output after the host reader closes.
    CloseOutput(OutputStream),
    /// Returns one frame of credit to the designated output.
    OutputAck(OutputStream),
}

impl ControlRequest {
    /// Interpret a complete control frame and reject a wrong tag or payload shape.
    pub fn decode(tag: u8, bytes: &[u8]) -> io::Result<Self> {
        match (tag, bytes) {
            (START, []) => Ok(Self::Start),
            (CONTINUE_CREATE, []) => Ok(Self::ContinueCreate),
            (SIGNAL, _) => Ok(Self::Signal(i32::from_be_bytes(fixed(bytes)?))),
            (PING, _) => Ok(Self::Ping(u32::from_be_bytes(fixed(bytes)?))),
            (RESIZE, _) => {
                let dims: [u8; 8] = fixed(bytes)?;
                Ok(Self::Resize(std::array::from_fn(|i| {
                    u16::from_be_bytes([dims[2 * i], dims[2 * i + 1]])
                })))
            }
            (CLOSE_STDOUT, []) => Ok(Self::CloseOutput(OutputStream::Stdout)),
            (CLOSE_STDERR, []) => Ok(Self::CloseOutput(OutputStream::Stderr)),
            (OUTPUT_ACK, [STDOUT]) => Ok(Self::OutputAck(OutputStream::Stdout)),
            (OUTPUT_ACK, [STDERR]) => Ok(Self::OutputAck(OutputStream::Stderr)),
            _ => Err(invalid_frame("invalid control request")),
        }
    }
}

/// Ordered stdin messages sent to PID 1 on the I/O channel.
#[derive(Debug, Eq, PartialEq)]
pub enum InputRequest {
    /// Bytes to deliver to the workload before the next input frame.
    Data(Vec<u8>),
    /// The host has finished sending input.
    Eof,
}

impl InputRequest {
    /// Interpret a complete stdin frame, transferring ownership of its data to the writer.
    pub fn decode(tag: u8, bytes: Vec<u8>) -> io::Result<Self> {
        match tag {
            STDIN if bytes.len() <= MAX_PAYLOAD => Ok(Self::Data(bytes)),
            STDIN_EOF if bytes.is_empty() => Ok(Self::Eof),
            _ => Err(invalid_frame("invalid stdin request")),
        }
    }
}

/// Lifecycle reports received by the PID proxy on the control channel.
#[derive(Debug, Eq, PartialEq)]
pub enum ControlReply {
    /// The prepared workload is waiting for start.
    Ready,
    /// Mount setup completed with PID 1 still outside the workload root.
    MountsReady,
    /// The child accepted the start request.
    /// PID 1 also waits for the gate to close without an error.
    Started,
    /// The agent completed the pending signal request.
    Signalled,
    /// The workload closed its stdin pipe. The proxy can release the host reader.
    StdinClosed,
    /// Signal delivery failed with this diagnostic.
    SignalError(Vec<u8>),
    /// A guest lifecycle operation failed with this diagnostic.
    Error(Vec<u8>),
    /// Raw terminal wait status for the configured guest workload.
    Exit(i32),
    /// Echo of the sequence number in the proxy’s keepalive challenge.
    Pong(u32),
}

impl ControlReply {
    /// Decode a reply and check that an exit status represents a terminal wait event.
    /// The receiver separately checks whether the reply matches an outstanding request.
    pub fn decode(tag: u8, bytes: Vec<u8>) -> io::Result<Self> {
        match tag {
            READY if bytes.is_empty() => Ok(Self::Ready),
            MOUNTS_READY if bytes.is_empty() => Ok(Self::MountsReady),
            STARTED if bytes.is_empty() => Ok(Self::Started),
            SIGNALLED if bytes.is_empty() => Ok(Self::Signalled),
            STDIN_CLOSED if bytes.is_empty() => Ok(Self::StdinClosed),
            SIGNAL_ERROR if bytes.len() <= MAX_PAYLOAD => Ok(Self::SignalError(bytes)),
            ERROR if bytes.len() <= MAX_PAYLOAD => Ok(Self::Error(bytes)),
            PONG => Ok(Self::Pong(u32::from_be_bytes(fixed(&bytes)?))),
            EXIT => {
                let raw = i32::from_be_bytes(fixed(&bytes)?);
                if !terminal_status(raw) {
                    return Err(invalid_frame("invalid guest wait status"));
                }
                Ok(Self::Exit(raw))
            }
            _ => Err(invalid_frame("invalid control reply")),
        }
    }
}

/// Stream data and ordered end markers delivered to the proxy's output sinks.
#[derive(Debug, Eq, PartialEq)]
pub enum OutputReply {
    /// Bytes read from the designated guest output.
    Data(OutputStream, Vec<u8>),
    /// The guest has finished sending the designated output.
    Eof(OutputStream),
    /// All workload output has been drained and the agent can shut down.
    Finished,
}

impl OutputReply {
    /// Decode a complete output frame without cloning the data payload.
    pub fn decode(tag: u8, bytes: Vec<u8>) -> io::Result<Self> {
        match tag {
            STDOUT if bytes.len() <= MAX_PAYLOAD => Ok(Self::Data(OutputStream::Stdout, bytes)),
            STDERR if bytes.len() <= MAX_PAYLOAD => Ok(Self::Data(OutputStream::Stderr, bytes)),
            STDOUT_EOF if bytes.is_empty() => Ok(Self::Eof(OutputStream::Stdout)),
            STDERR_EOF if bytes.is_empty() => Ok(Self::Eof(OutputStream::Stderr)),
            OUTPUT_EOF if bytes.is_empty() => Ok(Self::Finished),
            _ => Err(invalid_frame("invalid output reply")),
        }
    }
}

/// Read a fixed-width scalar or tuple only when the entire payload fits that width.
fn fixed<const N: usize>(bytes: &[u8]) -> io::Result<[u8; N]> {
    bytes
        .try_into()
        .map_err(|_| invalid_frame("incorrect frame payload size"))
}

/// Mark framing and peer payload errors as invalid protocol data.
fn invalid_frame(detail: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

/// Accept only wait statuses that can describe a process exit observed by guest PID 1.
/// The proxy may replay a terminating signal on its own process.
fn terminal_status(raw: i32) -> bool {
    if (0..=0xff00).contains(&raw) && raw & 0xff == 0 {
        return true;
    }
    let signal = libc::WTERMSIG(raw);
    (1..=0xff).contains(&raw)
        && libc::WIFSIGNALED(raw)
        && (1..=libc::SIGRTMAX()).contains(&signal)
        && !matches!(
            signal,
            libc::SIGSTOP
                | libc::SIGTSTP
                | libc::SIGTTIN
                | libc::SIGTTOU
                | libc::SIGCONT
                | libc::SIGCHLD
                | libc::SIGURG
                | libc::SIGWINCH
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appending_an_invalid_frame_preserves_queued_messages() {
        let mut queue = encode(READY, &[]).unwrap();
        let first = queue.clone();
        assert!(encode_into(&mut queue, OUTPUT_ACK, &[READY]).is_err());
        assert_eq!(queue, first);
        encode_into(&mut queue, SIGNAL, &15_i32.to_be_bytes()).unwrap();
        assert_eq!(decode(&mut queue).unwrap(), Some((READY, vec![])));
        assert_eq!(
            decode(&mut queue).unwrap(),
            Some((SIGNAL, 15_i32.to_be_bytes().to_vec()))
        );
    }

    #[test]
    fn control_scalars_and_terminal_dimensions_use_network_byte_order() {
        assert_eq!(
            ControlRequest::decode(SIGNAL, &15_i32.to_be_bytes()).unwrap(),
            ControlRequest::Signal(15)
        );
        assert_eq!(
            ControlRequest::decode(RESIZE, &[0, 24, 0, 80, 2, 0, 1, 0]).unwrap(),
            ControlRequest::Resize([24, 80, 512, 256])
        );
        assert_eq!(
            ControlReply::decode(EXIT, (7_i32 << 8).to_be_bytes().to_vec()).unwrap(),
            ControlReply::Exit(7 << 8)
        );
        assert_eq!(
            ControlReply::decode(EXIT, libc::SIGTERM.to_be_bytes().to_vec()).unwrap(),
            ControlReply::Exit(libc::SIGTERM)
        );
        assert!(ControlReply::decode(EXIT, 0xffff_i32.to_be_bytes().to_vec()).is_err());
    }

    #[test]
    fn request_and_reply_shapes_are_specific_to_the_channel() {
        assert_eq!(
            InputRequest::decode(STDIN, b"hello".to_vec()).unwrap(),
            InputRequest::Data(b"hello".to_vec())
        );
        assert_eq!(
            OutputReply::decode(STDERR_EOF, vec![]).unwrap(),
            OutputReply::Eof(OutputStream::Stderr)
        );
        assert_eq!(
            ControlRequest::decode(OUTPUT_ACK, &[STDOUT]).unwrap(),
            ControlRequest::OutputAck(OutputStream::Stdout)
        );
        assert!(ControlRequest::decode(STDIN, b"x").is_err());
        assert!(ControlRequest::decode(START, &[1]).is_err());
        assert!(ControlRequest::decode(OUTPUT_ACK, &[STDIN]).is_err());
        assert!(InputRequest::decode(RESIZE, vec![0; 8]).is_err());
        assert!(OutputReply::decode(OUTPUT_EOF, vec![0]).is_err());
        assert!(ControlReply::decode(READY, vec![0]).is_err());
    }
}
