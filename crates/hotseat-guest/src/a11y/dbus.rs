//! A minimal D-Bus client, enough for the accessibility bus and the
//! desktop portal's settings: the wire format (header fields, the basic
//! types, variants, and arrays and structs of them), `EXTERNAL`
//! authentication, method calls that all end by one deadline, and the
//! returns, errors and signals a peer serving calls sends.
//!
//! Decoding never panics and never allocates more than a message holds: a
//! message over [`MAX_MESSAGE_LEN`] is refused from its header alone.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use thiserror::Error;

/// The largest message read: far past any reply the accessibility bus
/// sends, far below what the D-Bus specification allows.
pub const MAX_MESSAGE_LEN: usize = 4 * 1024 * 1024;
/// The fixed part of a header: endianness, type, flags, version, body
/// length, serial and the header fields' length.
const FIXED_HEADER_LEN: usize = 16;
/// The header flag of a call whose sender wants no reply.
const NO_REPLY_EXPECTED: u8 = 0x01;
/// The longest line the bus may answer authentication with.
const MAX_AUTH_LINE: usize = 512;
/// The bus itself.
const BUS_NAME: &str = "org.freedesktop.DBus";
const BUS_PATH: &str = "/org/freedesktop/DBus";

/// Why a call failed.
#[derive(Debug, Error)]
pub enum DbusError {
    /// The socket failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The deadline passed.
    #[error("the bus didn't answer in time")]
    Timeout,
    /// The bus or the peer broke the protocol.
    #[error("the bus broke protocol: {0}")]
    Protocol(&'static str),
    /// The bus refused to authenticate us.
    #[error("the bus refused authentication")]
    Refused,
    /// The peer answered with an error.
    #[error("{name}: {message}")]
    Remote {
        /// The error's name, such as `org.freedesktop.DBus.Error.UnknownMethod`.
        name: String,
        /// Its message.
        message: String,
    },
}

type Result<T, E = DbusError> = std::result::Result<T, E>;

/// A message's type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A method call.
    Call,
    /// A method's return.
    Return,
    /// A method's error.
    Error,
    /// A signal.
    Signal,
}

impl Kind {
    const fn code(self) -> u8 {
        match self {
            Self::Call => 1,
            Self::Return => 2,
            Self::Error => 3,
            Self::Signal => 4,
        }
    }

    const fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Call),
            2 => Some(Self::Return),
            3 => Some(Self::Error),
            4 => Some(Self::Signal),
            _ => None,
        }
    }
}

/// One message. Encoded messages are little-endian; decoded ones keep the
/// sender's byte order for their body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Its type.
    pub kind: Kind,
    /// The sender's serial.
    pub serial: u32,
    /// The call a return or error answers.
    pub reply_serial: Option<u32>,
    /// The object.
    pub path: Option<String>,
    /// The interface.
    pub interface: Option<String>,
    /// The method or signal.
    pub member: Option<String>,
    /// An error's name.
    pub error_name: Option<String>,
    /// Who it is for.
    pub destination: Option<String>,
    /// Who sent it, as the bus names them.
    pub sender: Option<String>,
    /// The body's signature.
    pub signature: String,
    /// The body.
    pub body: Vec<u8>,
    /// Whether the body is big-endian.
    pub big_endian: bool,
    /// Whether the sender asked for no reply (`NO_REPLY_EXPECTED`).
    pub no_reply_expected: bool,
}

impl Message {
    /// A method call of `member` on `interface` at `path` of `destination`,
    /// with a little-endian `body` of `signature`.
    #[must_use]
    pub fn call(
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            kind: Kind::Call,
            serial: 0,
            reply_serial: None,
            path: Some(path.to_owned()),
            interface: Some(interface.to_owned()),
            member: Some(member.to_owned()),
            error_name: None,
            destination: Some(destination.to_owned()),
            sender: None,
            signature: signature.to_owned(),
            body,
            big_endian: false,
            no_reply_expected: false,
        }
    }

    /// The return answering `call`, with a little-endian `body` of
    /// `signature`.
    #[must_use]
    pub fn method_return(call: &Self, signature: &str, body: Vec<u8>) -> Self {
        Self {
            kind: Kind::Return,
            serial: 0,
            reply_serial: Some(call.serial),
            path: None,
            interface: None,
            member: None,
            error_name: None,
            destination: call.sender.clone(),
            sender: None,
            signature: signature.to_owned(),
            body,
            big_endian: false,
            no_reply_expected: false,
        }
    }

    /// The error `name` answering `call`, saying `message`.
    #[must_use]
    pub fn error_reply(call: &Self, name: &str, message: &str) -> Self {
        let mut body = Writer::default();
        body.string(message);
        Self {
            kind: Kind::Error,
            error_name: Some(name.to_owned()),
            ..Self::method_return(call, "s", body.buf)
        }
    }

    /// The signal `member` of `interface` from `path`, to whoever listens,
    /// with a little-endian `body` of `signature`.
    #[must_use]
    pub fn signal(
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: Vec<u8>,
    ) -> Self {
        Self {
            kind: Kind::Signal,
            destination: None,
            ..Self::call("", path, interface, member, signature, body)
        }
    }

    /// The message on the wire, little-endian.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Writer::default();
        out.byte(b'l');
        out.byte(self.kind.code());
        out.byte(if self.no_reply_expected {
            NO_REPLY_EXPECTED
        } else {
            0
        });
        out.byte(1);
        out.u32(len_u32(self.body.len()));
        out.u32(self.serial);
        out.array(8, |out| {
            let strings = [
                (1, "o", &self.path),
                (2, "s", &self.interface),
                (3, "s", &self.member),
                (4, "s", &self.error_name),
                (6, "s", &self.destination),
                (7, "s", &self.sender),
            ];
            for (code, signature, value) in strings {
                if let Some(value) = value {
                    out.pad(8);
                    out.byte(code);
                    out.signature(signature);
                    out.string(value);
                }
            }
            if let Some(serial) = self.reply_serial {
                out.pad(8);
                out.byte(5);
                out.signature("u");
                out.u32(serial);
            }
            if !self.signature.is_empty() {
                out.pad(8);
                out.byte(8);
                out.signature("g");
                out.signature(&self.signature);
            }
        });
        out.pad(8);
        out.buf.extend_from_slice(&self.body);
        out.buf
    }

    /// The first message in `buf` and the bytes it took, or `None` when
    /// `buf` ends before it does.
    ///
    /// # Errors
    ///
    /// [`DbusError::Protocol`] when the bytes are not a message.
    pub fn decode(buf: &[u8]) -> Result<Option<(Self, usize)>> {
        if buf.len() < FIXED_HEADER_LEN {
            return Ok(None);
        }
        let big_endian = match buf[0] {
            b'l' => false,
            b'B' => true,
            _ => return Err(DbusError::Protocol("unknown byte order")),
        };
        let mut header = Reader::new(buf, big_endian);
        header.byte()?;
        let kind = Kind::from_code(header.byte()?).ok_or(DbusError::Protocol("unknown type"))?;
        let no_reply_expected = header.byte()? & NO_REPLY_EXPECTED != 0;
        if header.byte()? != 1 {
            return Err(DbusError::Protocol("unknown protocol version"));
        }
        let body_len = to_usize(header.u32()?)?;
        let serial = header.u32()?;
        if serial == 0 {
            return Err(DbusError::Protocol("a message's serial is never 0"));
        }
        let fields_len = to_usize(header.u32()?)?;
        let fields_end = FIXED_HEADER_LEN
            .checked_add(fields_len)
            .ok_or(DbusError::Protocol("header too long"))?;
        let body_start = fields_end
            .checked_next_multiple_of(8)
            .ok_or(DbusError::Protocol("header too long"))?;
        let total = body_start
            .checked_add(body_len)
            .filter(|total| *total <= MAX_MESSAGE_LEN)
            .ok_or(DbusError::Protocol("message too long"))?;
        if buf.len() < total {
            return Ok(None);
        }
        let mut message = Self {
            kind,
            serial,
            reply_serial: None,
            path: None,
            interface: None,
            member: None,
            error_name: None,
            destination: None,
            sender: None,
            signature: String::new(),
            body: buf[body_start..total].to_vec(),
            big_endian,
            no_reply_expected,
        };
        let mut fields = Reader::new(&buf[..fields_end], big_endian);
        fields.pos = FIXED_HEADER_LEN;
        while fields.pos < fields_end {
            fields.pad(8)?;
            let code = fields.byte()?;
            let signature = fields.signature()?;
            match (code, signature.as_str()) {
                (1, "o") => message.path = Some(fields.string()?),
                (2, "s") => message.interface = Some(fields.string()?),
                (3, "s") => message.member = Some(fields.string()?),
                (4, "s") => message.error_name = Some(fields.string()?),
                (5, "u") => message.reply_serial = Some(fields.u32()?),
                (6, "s") => message.destination = Some(fields.string()?),
                (7, "s") => message.sender = Some(fields.string()?),
                (8, "g") => message.signature = fields.signature()?,
                // Fields this client has no use for, such as `UNIX_FDS`.
                (_, other) => fields.skip_basic(other)?,
            }
        }
        Ok(Some((message, total)))
    }

    /// Reads the body.
    #[must_use]
    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.body, self.big_endian)
    }
}

/// A length for the wire; nothing this client sends comes near 4 GiB.
fn len_u32(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn to_usize(value: u32) -> Result<usize> {
    usize::try_from(value).map_err(|_| DbusError::Protocol("length too large"))
}

/// Writes little-endian values, each aligned as D-Bus aligns it. The
/// buffer starts 8-aligned, as a header and a body do.
#[derive(Debug, Default)]
pub struct Writer {
    /// What was written.
    pub buf: Vec<u8>,
}

impl Writer {
    /// Pads with zeros to a multiple of `align`.
    pub fn pad(&mut self, align: usize) {
        let padded = self.buf.len().next_multiple_of(align);
        self.buf.resize(padded, 0);
    }

    /// A `y`.
    pub fn byte(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// A `u`.
    pub fn u32(&mut self, value: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// An `i`.
    pub fn i32(&mut self, value: i32) {
        self.pad(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// An `s` or an `o`.
    pub fn string(&mut self, value: &str) {
        self.u32(len_u32(value.len()));
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    /// A `g`, at most 255 bytes.
    pub fn signature(&mut self, value: &str) {
        self.buf.push(u8::try_from(value.len()).unwrap_or(u8::MAX));
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    /// An array whose elements align to `align`, written by `elements`.
    pub fn array(&mut self, align: usize, elements: impl FnOnce(&mut Self)) {
        self.pad(4);
        let len_at = self.buf.len();
        self.buf.extend_from_slice(&[0; 4]);
        self.pad(align);
        let start = self.buf.len();
        elements(self);
        let len = len_u32(self.buf.len() - start);
        self.buf[len_at..len_at + 4].copy_from_slice(&len.to_le_bytes());
    }

    /// A `v` holding a value of `signature`, written by `value`.
    pub fn variant(&mut self, signature: &str, value: impl FnOnce(&mut Self)) {
        self.signature(signature);
        value(self);
    }

    /// A `v` holding a string of `signature`.
    pub fn variant_string(&mut self, signature: &str, value: &str) {
        self.variant(signature, |out| out.string(value));
    }

    /// A dictionary entry, `{s…}`, of `key` and the value written by
    /// `value`: an element of an array aligned to 8.
    pub fn dict_entry(&mut self, key: &str, value: impl FnOnce(&mut Self)) {
        self.pad(8);
        self.string(key);
        value(self);
    }
}

/// Reads values, each aligned as D-Bus aligns it, from a buffer that starts
/// 8-aligned.
#[derive(Debug)]
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> Reader<'a> {
    /// Reads `buf` in the byte order given.
    #[must_use]
    pub const fn new(buf: &'a [u8], big_endian: bool) -> Self {
        Self {
            buf,
            pos: 0,
            big_endian,
        }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|end| *end <= self.buf.len())
            .ok_or(DbusError::Protocol("value past the end"))?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    /// Skips the padding to a multiple of `align`.
    ///
    /// # Errors
    ///
    /// When the buffer ends first.
    pub fn pad(&mut self, align: usize) -> Result<()> {
        let padded = self.pos.next_multiple_of(align);
        self.take(padded - self.pos).map(drop)
    }

    /// A `y`.
    ///
    /// # Errors
    ///
    /// When the buffer ends first.
    pub fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    /// A `u`.
    ///
    /// # Errors
    ///
    /// When the buffer ends first.
    pub fn u32(&mut self) -> Result<u32> {
        self.pad(4)?;
        let bytes: [u8; 4] = self
            .take(4)?
            .try_into()
            .map_err(|_| DbusError::Protocol("short value"))?;
        Ok(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    /// A `b`: a `u` of 0 or 1.
    ///
    /// # Errors
    ///
    /// When the buffer ends first, or the value is neither.
    pub fn bool(&mut self) -> Result<bool> {
        match self.u32()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DbusError::Protocol("boolean isn't 0 or 1")),
        }
    }

    /// An `i`.
    ///
    /// # Errors
    ///
    /// When the buffer ends first.
    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_ne_bytes(self.u32()?.to_ne_bytes()))
    }

    /// An `s` or an `o`.
    ///
    /// # Errors
    ///
    /// When the buffer ends first, or the string isn't UTF-8 ending in NUL.
    pub fn string(&mut self) -> Result<String> {
        let len = to_usize(self.u32()?)?;
        self.text(len)
    }

    /// A `g`.
    ///
    /// # Errors
    ///
    /// As [`Reader::string`].
    pub fn signature(&mut self) -> Result<String> {
        let len = usize::from(self.byte()?);
        self.text(len)
    }

    fn text(&mut self, len: usize) -> Result<String> {
        let bytes = self.take(len)?;
        if self.byte()? != 0 {
            return Err(DbusError::Protocol("string without its NUL"));
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| DbusError::Protocol("string isn't UTF-8"))
    }

    /// An array's length, aligned to its elements' `align`: returns where
    /// the array ends.
    ///
    /// # Errors
    ///
    /// When the array runs past the buffer.
    pub fn array(&mut self, align: usize) -> Result<usize> {
        let len = to_usize(self.u32()?)?;
        self.pad(align)?;
        self.pos
            .checked_add(len)
            .filter(|end| *end <= self.buf.len())
            .ok_or(DbusError::Protocol("array past the end"))
    }

    /// Where the reader is.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Skips one value of a basic type.
    fn skip_basic(&mut self, signature: &str) -> Result<()> {
        match signature {
            "y" => self.take(1).map(drop),
            "n" | "q" => {
                self.pad(2)?;
                self.take(2).map(drop)
            }
            "b" | "i" | "u" | "h" => self.u32().map(drop),
            "x" | "t" | "d" => {
                self.pad(8)?;
                self.take(8).map(drop)
            }
            "s" | "o" => self.string().map(drop),
            "g" => self.signature().map(drop),
            _ => Err(DbusError::Protocol("unknown header field type")),
        }
    }
}

/// A connection to a bus, every call on it ending by one deadline.
#[derive(Debug)]
pub struct Connection {
    stream: UnixStream,
    received: Vec<u8>,
    next_serial: u32,
    deadline: Instant,
}

impl Connection {
    /// Connects to the bus at `path`, authenticates as this process's user
    /// and says hello, all by `deadline`, as every later call must end.
    ///
    /// # Errors
    ///
    /// When the bus isn't there, refuses us, or doesn't answer in time.
    pub fn open(path: &Path, deadline: Instant) -> Result<Self> {
        let stream = UnixStream::connect(path)?;
        let mut connection = Self {
            stream,
            received: Vec::new(),
            next_serial: 1,
            deadline,
        };
        connection.authenticate()?;
        connection.call(BUS_NAME, BUS_PATH, BUS_NAME, "Hello", "", Vec::new())?;
        Ok(connection)
    }

    /// Asks the bus for the well-known `name`, by the deadline.
    ///
    /// # Errors
    ///
    /// [`DbusError::Refused`] when another peer owns it, and as
    /// [`Connection::call`].
    pub fn request_name(&mut self, name: &str) -> Result<()> {
        /// `DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER` and `_ALREADY_OWNER`.
        const OWNER: [u32; 2] = [1, 4];
        let mut body = Writer::default();
        body.string(name);
        body.u32(0);
        let reply = self.call(BUS_NAME, BUS_PATH, BUS_NAME, "RequestName", "su", body.buf)?;
        if OWNER.contains(&reply.reader().u32()?) {
            Ok(())
        } else {
            Err(DbusError::Refused)
        }
    }

    /// Its socket, what was read past the last answer, and the next serial:
    /// for a peer that goes on to serve calls itself, without a deadline.
    #[must_use]
    pub fn into_parts(self) -> (UnixStream, Vec<u8>, u32) {
        (self.stream, self.received, self.next_serial)
    }

    /// The time left, or [`DbusError::Timeout`].
    fn remaining(&self) -> Result<Duration> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            Err(DbusError::Timeout)
        } else {
            Ok(left)
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write_all(bytes).map_err(timed_out)
    }

    /// Reads more from the bus into `received`.
    fn fill(&mut self) -> Result<()> {
        let mut chunk = [0; 16 * 1024];
        let read = loop {
            self.stream.set_read_timeout(Some(self.remaining()?))?;
            match self.stream.read(&mut chunk) {
                // A signal, such as `SIGCHLD` to PID 1, cut the read short:
                // read again within what is left of the deadline.
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                read => break read.map_err(timed_out)?,
            }
        };
        match read {
            0 => Err(DbusError::Protocol("the bus hung up")),
            read => {
                self.received.extend_from_slice(&chunk[..read]);
                Ok(())
            }
        }
    }

    /// `EXTERNAL` authentication as this process's user: the bus checks it
    /// against the socket's credentials.
    fn authenticate(&mut self) -> Result<()> {
        let uid = rustix::process::getuid().as_raw().to_string();
        let hex = uid.bytes().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        self.write(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
        let line = loop {
            if let Some(end) = self.received.windows(2).position(|pair| pair == b"\r\n") {
                let line: Vec<u8> = self.received.drain(..end + 2).collect();
                break line;
            }
            if self.received.len() > MAX_AUTH_LINE {
                return Err(DbusError::Protocol("authentication line too long"));
            }
            self.fill()?;
        };
        if !line.starts_with(b"OK ") {
            return Err(DbusError::Refused);
        }
        self.write(b"BEGIN\r\n")
    }

    /// Calls `member` and waits for its answer, skipping the signals that
    /// come before it.
    ///
    /// # Errors
    ///
    /// [`DbusError::Remote`] when the peer answers with an error, and as
    /// [`Connection::open`].
    pub fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: Vec<u8>,
    ) -> Result<Message> {
        self.send(Message::call(
            destination,
            path,
            interface,
            member,
            signature,
            body,
        ))
    }

    /// Sends `call`, a [`Message::call`], and waits for its answer, as
    /// [`Connection::call`] does.
    ///
    /// # Errors
    ///
    /// As [`Connection::call`].
    pub fn send(&mut self, call: Message) -> Result<Message> {
        self.send_all(vec![call])?
            .pop()
            .ok_or(DbusError::Protocol("a call went unanswered"))?
    }

    /// Sends every one of `calls` at once, each a [`Message::call`], then
    /// waits for all their answers, skipping the signals between them: the
    /// bus and the peers work through them while earlier answers travel
    /// back, rather than one round trip after another. Answers come in the
    /// order called, each [`DbusError::Remote`] when its peer answered with
    /// an error.
    ///
    /// # Errors
    ///
    /// As [`Connection::open`], when the connection fails: then no call is
    /// answered.
    pub fn send_all(&mut self, calls: Vec<Message>) -> Result<Vec<Result<Message>>> {
        if calls.is_empty() {
            return Ok(Vec::new());
        }
        let mut serials = Vec::with_capacity(calls.len());
        let mut bytes = Vec::new();
        for mut call in calls {
            call.serial = self.next_serial;
            self.next_serial = self.next_serial.wrapping_add(1).max(1);
            serials.push(call.serial);
            bytes.extend(call.encode());
        }
        self.write(&bytes)?;
        let mut answers: Vec<Option<Result<Message>>> = serials.iter().map(|_| None).collect();
        let mut waiting = serials.len();
        while waiting > 0 {
            let message = self.next_message()?;
            let Some(answer) = message
                .reply_serial
                .and_then(|serial| serials.iter().position(|&sent| sent == serial))
                .and_then(|index| answers.get_mut(index))
                .filter(|answer| answer.is_none())
            else {
                continue;
            };
            *answer = match message.kind {
                Kind::Return => Some(Ok(message)),
                Kind::Error => {
                    let detail = if message.signature.starts_with('s') {
                        message.reader().string().unwrap_or_default()
                    } else {
                        String::new()
                    };
                    Some(Err(DbusError::Remote {
                        name: message.error_name.unwrap_or_default(),
                        message: detail,
                    }))
                }
                Kind::Call | Kind::Signal => continue,
            };
            waiting -= 1;
        }
        Ok(answers
            .into_iter()
            .map(|answer| answer.unwrap_or(Err(DbusError::Protocol("a call went unanswered"))))
            .collect())
    }

    fn next_message(&mut self) -> Result<Message> {
        loop {
            if let Some((message, used)) = Message::decode(&self.received)? {
                self.received.drain(..used);
                return Ok(message);
            }
            self.fill()?;
        }
    }
}

/// A socket timeout is the deadline passing.
fn timed_out(error: io::Error) -> DbusError {
    if matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        DbusError::Timeout
    } else {
        DbusError::Io(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Hello` as the specification lays it out: the fixed header, then
    /// each field 8-aligned as `(code, signature, value)`, then no body.
    #[test]
    fn a_call_encodes_byte_for_byte() {
        let mut hello = Message::call(BUS_NAME, BUS_PATH, BUS_NAME, "Hello", "", Vec::new());
        hello.serial = 1;
        let mut expected = vec![b'l', 1, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0];
        // Path (30 bytes, padded to 32), interface (29, to 32), member (14,
        // to 16) and destination (29, unpadded at the end): 109 bytes.
        expected.extend_from_slice(&109_u32.to_le_bytes());
        expected.extend_from_slice(&[1, 1, b'o', 0, 21, 0, 0, 0]);
        expected.extend_from_slice(b"/org/freedesktop/DBus\0\0\0");
        expected.extend_from_slice(&[2, 1, b's', 0, 20, 0, 0, 0]);
        expected.extend_from_slice(b"org.freedesktop.DBus\0\0\0\0");
        expected.extend_from_slice(&[3, 1, b's', 0, 5, 0, 0, 0]);
        expected.extend_from_slice(b"Hello\0\0\0");
        expected.extend_from_slice(&[6, 1, b's', 0, 20, 0, 0, 0]);
        expected.extend_from_slice(b"org.freedesktop.DBus\0");
        // The header pads to 8 before the (empty) body.
        expected.extend_from_slice(&[0, 0, 0]);
        assert_eq!(hello.encode(), expected);
    }

    #[test]
    fn messages_round_trip_with_their_bodies() {
        let mut body = Writer::default();
        body.array(8, |out| {
            for (name, path) in [(":1.4", "/a/1"), (":1.5", "/a/2")] {
                out.pad(8);
                out.string(name);
                out.string(path);
            }
        });
        let mut reply = Message::call(":1.9", "/x", "i.f", "M", "a(so)", body.buf);
        reply.kind = Kind::Return;
        reply.serial = 7;
        reply.reply_serial = Some(3);
        let bytes = reply.encode();
        let (decoded, used) = Message::decode(&bytes).expect("valid").expect("whole");
        assert_eq!(used, bytes.len());
        assert_eq!(decoded, reply);
        let mut reader = decoded.reader();
        let end = reader.array(8).expect("array");
        let mut children = Vec::new();
        while reader.position() < end {
            reader.pad(8).expect("aligned");
            children.push((reader.string().expect("s"), reader.string().expect("o")));
        }
        assert_eq!(
            children,
            [
                (":1.4".to_owned(), "/a/1".to_owned()),
                (":1.5".to_owned(), "/a/2".to_owned())
            ]
        );
    }

    #[test]
    fn a_partial_message_asks_for_more_and_a_big_endian_one_reads() {
        let mut call = Message::call("d", "/p", "i.f", "M", "", Vec::new());
        call.serial = 2;
        let bytes = call.encode();
        for cut in 0..bytes.len() {
            assert!(matches!(Message::decode(&bytes[..cut]), Ok(None)), "{cut}");
        }
        // The same call from a big-endian peer: only the numbers differ.
        let mut big = bytes.clone();
        big[0] = b'B';
        for at in [4, 8, 12] {
            big[at..at + 4].reverse();
        }
        for at in [20, 36, 52, 68] {
            big[at..at + 4].reverse();
        }
        let (decoded, _) = Message::decode(&big).expect("valid").expect("whole");
        assert_eq!(decoded.serial, 2);
        assert_eq!(decoded.member.as_deref(), Some("M"));
        assert!(decoded.big_endian);
    }

    #[test]
    fn returns_errors_and_signals_round_trip() {
        let mut call = Message::call("d", "/p", "i.f", "M", "", Vec::new());
        call.serial = 9;
        call.sender = Some(":1.7".to_owned());
        let mut body = Writer::default();
        body.array(8, |out| {
            out.dict_entry("k", |out| {
                out.variant("v", |out| out.variant("u", |out| out.u32(5)));
            });
        });
        let answers = [
            Message::method_return(&call, "a{sv}", body.buf),
            Message::error_reply(&call, "e.Failed", "no"),
        ];
        for mut answer in answers {
            answer.serial = 10;
            let (decoded, _) = Message::decode(&answer.encode())
                .expect("valid")
                .expect("whole");
            assert_eq!(decoded.reply_serial, Some(9));
            assert_eq!(decoded.destination.as_deref(), Some(":1.7"));
            assert_eq!(decoded, answer);
        }
        let mut signal = Message::signal("/p", "i.f", "Changed", "", Vec::new());
        signal.serial = 11;
        let (decoded, _) = Message::decode(&signal.encode())
            .expect("valid")
            .expect("whole");
        assert_eq!(decoded.kind, Kind::Signal);
        assert_eq!(decoded.destination, None);
        assert_eq!(decoded.member.as_deref(), Some("Changed"));
    }

    #[test]
    fn a_boolean_is_0_or_1_and_nothing_else() {
        let mut body = Writer::default();
        for value in [0, 1, 2] {
            body.u32(value);
        }
        let mut reader = Reader::new(&body.buf, false);
        assert!(!reader.bool().expect("false"));
        assert!(reader.bool().expect("true"));
        assert!(matches!(reader.bool(), Err(DbusError::Protocol(_))));
    }

    #[test]
    fn malformed_and_oversized_messages_are_refused() {
        let mut call = Message::call("d", "/p", "i.f", "M", "", Vec::new());
        call.serial = 1;
        let good = call.encode();
        let mut order = good.clone();
        order[0] = b'x';
        let mut version = good.clone();
        version[3] = 2;
        let mut huge = good.clone();
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut string = good.clone();
        // The path's length now runs past the header.
        string[20..24].copy_from_slice(&200_u32.to_le_bytes());
        let mut unnumbered = good.clone();
        unnumbered[8..12].copy_from_slice(&0_u32.to_le_bytes());
        for bad in [order, version, huge, string, unnumbered] {
            assert!(Message::decode(&bad).is_err());
        }
    }

    #[test]
    fn a_call_that_wants_no_reply_says_so_both_ways() {
        let mut call = Message::call("d", "/p", "i.f", "M", "", Vec::new());
        call.serial = 4;
        let plain = call.encode();
        assert_eq!(plain[2], 0);
        let (decoded, _) = Message::decode(&plain).expect("valid").expect("whole");
        assert!(!decoded.no_reply_expected);

        call.no_reply_expected = true;
        let quiet = call.encode();
        assert_eq!(quiet[2], NO_REPLY_EXPECTED);
        let (decoded, _) = Message::decode(&quiet).expect("valid").expect("whole");
        assert!(decoded.no_reply_expected);
        assert_eq!(decoded, call);
        // Other flags, such as `NO_AUTO_START`, say nothing of a reply.
        let mut other = plain;
        other[2] = 0x02;
        let (decoded, _) = Message::decode(&other).expect("valid").expect("whole");
        assert!(!decoded.no_reply_expected);
    }

    #[test]
    fn send_all_handles_empty_out_of_order_signals_errors_and_duplicate_serials() {
        let (client, mut server) = UnixStream::pair().expect("socketpair");
        let mut connection = Connection {
            stream: client,
            received: Vec::new(),
            next_serial: 1,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        assert!(connection.send_all(Vec::new()).expect("empty").is_empty());

        let calls = vec![
            Message::call("d", "/p", "i.f", "First", "", Vec::new()),
            Message::call("d", "/p", "i.f", "Second", "", Vec::new()),
            Message::call("d", "/p", "i.f", "Third", "", Vec::new()),
        ];
        let responder = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let mut decoded = Vec::new();
            let mut chunk = [0_u8; 4096];
            while decoded.len() < 3 {
                let n = server.read(&mut chunk).expect("reads calls");
                assert!(n > 0);
                buf.extend_from_slice(&chunk[..n]);
                while let Some((msg, used)) = Message::decode(&buf).expect("valid call") {
                    buf.drain(..used);
                    decoded.push(msg);
                }
            }
            // Send interleaved signal, out-of-order reply for 3rd, error for 2nd,
            // duplicate reply for 3rd (must be ignored), then reply for 1st.
            let mut signal = Message::signal("/p", "i.f", "Noise", "", Vec::new());
            signal.serial = 100;
            let mut reply3 = Message::method_return(&decoded[2], "s", {
                let mut w = Writer::default();
                w.string("three");
                w.buf
            });
            reply3.serial = 101;
            let mut err2 = Message::error_reply(&decoded[1], "e.Boom", "bad second");
            err2.serial = 102;
            let mut dup3 = Message::method_return(&decoded[2], "s", {
                let mut w = Writer::default();
                w.string("duplicate");
                w.buf
            });
            dup3.serial = 103;
            let mut reply1 = Message::method_return(&decoded[0], "s", {
                let mut w = Writer::default();
                w.string("one");
                w.buf
            });
            reply1.serial = 104;
            for msg in [signal, reply3, err2, dup3, reply1] {
                server.write_all(&msg.encode()).expect("writes reply");
            }
            // Keep the peer open until the client finishes reading and drops
            // its end (macOS rejects `SO_RCVTIMEO` on a peer-closed socket).
            let _ = server.read(&mut [0; 1]);
        });

        let results = connection.send_all(calls).expect("send_all");
        drop(connection);
        responder.join().expect("responder");
        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0]
                .as_ref()
                .expect("first ok")
                .reader()
                .string()
                .expect("s"),
            "one"
        );
        assert!(matches!(
            &results[1],
            Err(DbusError::Remote { name, message }) if name == "e.Boom" && message == "bad second"
        ));
        assert_eq!(
            results[2]
                .as_ref()
                .expect("third ok")
                .reader()
                .string()
                .expect("s"),
            "three"
        );
    }
}
