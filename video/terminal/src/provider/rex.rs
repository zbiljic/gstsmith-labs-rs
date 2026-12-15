//! The Rex server API.
//!
//! A session holds one control connection, the WebSocket at
//! `/api/control` (subprotocol `rex.control.v1`) on the server's Unix
//! socket, attached to the Rex session that holds the block. A read asks
//! for the block's size and for its screen and scrollback as escape
//! sequences (`format` with `format: vt`): one line per terminal row,
//! scrollback first, each row with its styles reset at both ends. The
//! screen is the last `rows` lines, decoded into a fresh grid; nothing is
//! carried from one read to the next.
//!
//! Program status is read once on connect, then followed through the
//! block's `program_status_changed` and `program_status_removed` events.
//! Events the status read already covers are skipped by their `seq`. Only
//! methods that read are called: the session never owns, resizes or
//! types into the block.
//!
//! A block ID is never reused, and a restarted server restores its blocks
//! under the same IDs, so a block seen again after a restart is the same
//! terminal. Its program may have started again.

use serde::Deserialize;
use serde_json::Value;

use super::{Kind, ProgramRecord, ProviderError, Records, Status, bounded_label};
use crate::screen::{MAX_COLUMNS, MAX_ROWS, Screen};

#[cfg(unix)]
pub use client::{Rex, resolve_socket};

/// The control API revision this client was written for. A newer server
/// translates to it; an older one closes the connection.
pub const API_REVISION: u64 = 31;

/// The creator of terminal blocks, and the prefix of their methods.
pub const TERMINAL: &str = "com.superlogical.terminal";

#[derive(Debug, Deserialize)]
pub struct Size {
    pub columns: u32,
    pub rows: u32,
}

#[derive(Debug, Deserialize)]
pub struct Formatted {
    pub content: String,
}

#[derive(Debug, Deserialize)]
pub struct StatusList {
    pub records: Vec<RexRecord>,
}

/// One program record as Rex reports it. Its title, message and owner
/// are not read.
#[derive(Clone, Debug, Deserialize)]
pub struct RexRecord {
    #[serde(default)]
    pub id: Option<String>,
    pub state: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub progress: Option<u64>,
    #[serde(default)]
    pub kind: Option<String>,
}

/// A block ID, as Rex writes it: `block:` and a UUID.
#[must_use]
pub fn is_block_id(id: &str) -> bool {
    let Some(uuid) = id.strip_prefix("block:") else {
        return false;
    };
    let groups: Vec<&str> = uuid.split('-').collect();
    groups.iter().map(|group| group.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|group| group.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The longest OSC 7501 sequence, and so the longest record ID.
const MAX_RECORD_ID: usize = 4096;

/// A record ID: Rex writes the root record's as empty or leaves it out.
/// IDs are kept whole, so two records never merge into one.
fn record_id(id: Option<&str>) -> Option<String> {
    id.filter(|id| !id.is_empty()).map(|id| {
        let id: String = id.chars().filter(|c| !c.is_control()).collect();
        let mut end = id.len().min(MAX_RECORD_ID);
        while !id.is_char_boundary(end) {
            end -= 1;
        }
        id.get(..end).unwrap_or_default().to_owned()
    })
}

/// A record in this crate's terms. A state this crate does not know is
/// `idle`, as Rex asks.
#[must_use]
pub fn record(record: &RexRecord) -> (Option<String>, ProgramRecord) {
    (
        record_id(record.id.as_deref()),
        ProgramRecord {
            status: Status::parse(&record.state).unwrap_or(Status::Idle),
            app: record.app.as_deref().and_then(bounded_label),
            progress: record
                .progress
                .map(|progress| u8::try_from(progress.min(100)).unwrap_or(100)),
            kind: record.kind.as_deref().and_then(Kind::parse),
        },
    )
}

/// The complete record set of a status read.
#[must_use]
pub fn records(list: &StatusList) -> Records {
    list.records.iter().map(record).collect()
}

/// The screen of a `vt` read: its last `rows` lines, in a grid of the
/// terminal's size. The lines above are scrollback.
#[must_use]
pub fn screen(content: &str, columns: u16, rows: u16) -> Screen {
    let start = content
        .rmatch_indices("\r\n")
        .nth(usize::from(rows.max(1)) - 1)
        .map_or(0, |(at, _)| at + 2);
    Screen::decode(content.get(start..).unwrap_or_default(), columns, rows)
}

/// The grid size of a size read.
#[must_use]
pub fn dimensions(size: &Size) -> (u16, u16) {
    let clamp = |value: u32, max: u16| u16::try_from(value).unwrap_or(max).clamp(1, max);
    (clamp(size.columns, MAX_COLUMNS), clamp(size.rows, MAX_ROWS))
}

/// A failed request by its error code. `not_found` and `conflict` can
/// mean the block moved to another session, which a new connection
/// finds; a block gone for good is then not found at all.
#[must_use]
pub fn failure(code: &str) -> ProviderError {
    match code {
        "not_found" | "session_not_found" => ProviderError::Unavailable("not-found"),
        "too_large" => ProviderError::Unavailable("too-large"),
        "bad_request" | "method_not_found" | "revision_too_low" => {
            ProviderError::Config(format!("the Rex server rejected a request: {code}"))
        }
        "conflict" => ProviderError::Unavailable("conflict"),
        _ => ProviderError::Unavailable("error-reply"),
    }
}

/// What one control event means for the block.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// Replace a record, or remove it with `None`.
    Status {
        id: Option<String>,
        record: Option<ProgramRecord>,
    },
    /// The block is gone for good.
    Removed(&'static str),
    /// The session or the server is going away: connect again to find out
    /// whether the block is still there.
    Lost(&'static str),
    /// An event about the block was dropped: read its status again.
    Gap,
    /// The terminal changed size: a size and a screen read around it may
    /// not match.
    Resized,
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value.get(field).and_then(Value::as_str)
}

/// The changes an event, the `payload` of an event message, makes to the
/// block `block_id` in session `session_id`. Everything else is ignored.
#[must_use]
pub fn changes(event: &Value, session_id: &str, block_id: &str) -> Vec<Change> {
    let payload = event.get("payload").unwrap_or(&Value::Null);
    match text(event, "type") {
        Some("session_event") if text(payload, "session_id") == Some(session_id) => {
            let inner = payload.get("event").unwrap_or(&Value::Null);
            let fields = inner.get("payload").unwrap_or(&Value::Null);
            if text(fields, "block_id") != Some(block_id) {
                return Vec::new();
            }
            match text(inner, "type") {
                Some("block_event") => block_event(fields),
                // `session` is also a server that stops, and a close
                // without a reason may be one: connect again to find out.
                Some("block_closed") => vec![match text(fields, "reason") {
                    Some("exit") => Change::Removed("exited"),
                    Some("session") | None => Change::Lost("closed"),
                    Some(_) => Change::Removed("closed"),
                }],
                _ => Vec::new(),
            }
        }
        Some("session_destroyed") if text(payload, "session_id") == Some(session_id) => {
            vec![Change::Lost("closed")]
        }
        Some("event_dropped")
            if text(payload, "session_id").is_none_or(|id| id == session_id)
                && text(payload, "block_id").is_none_or(|id| id == block_id) =>
        {
            vec![Change::Gap]
        }
        _ => Vec::new(),
    }
}

fn block_event(fields: &Value) -> Vec<Change> {
    let event = fields.get("payload").unwrap_or(&Value::Null);
    match text(fields, "name") {
        Some("program_status_changed") => {
            match event
                .get("record")
                .cloned()
                .map(serde_json::from_value::<RexRecord>)
            {
                Some(Ok(reported)) => {
                    let (_, record) = record(&reported);
                    vec![Change::Status {
                        id: record_id(text(event, "id")),
                        record: Some(record),
                    }]
                }
                // A record that cannot be read: read them all again.
                _ => vec![Change::Gap],
            }
        }
        Some("program_status_removed") => event.get("ids").and_then(Value::as_array).map_or_else(
            || vec![Change::Gap],
            |ids| {
                ids.iter()
                    .map(|id| Change::Status {
                        id: record_id(id.as_str()),
                        record: None,
                    })
                    .collect()
            },
        ),
        Some("child_exited") => vec![Change::Removed("exited")],
        Some("size_changed") => vec![Change::Resized],
        _ => Vec::new(),
    }
}

/// The terminal blocks of a session's block list, detached ones included,
/// with their labels.
#[must_use]
pub fn terminals(list: &Value) -> Vec<(String, String)> {
    list.get("blocks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|block| block.get("creator_name").and_then(Value::as_str) == Some(TERMINAL))
        .filter_map(|block| {
            let id = block.get("block_id").and_then(Value::as_str)?;
            let label = block.get("label").and_then(Value::as_str);
            Some((id.to_owned(), label.unwrap_or_default().to_owned()))
        })
        .collect()
}

/// Decode `%XX` escapes, as in a `unix://` address.
fn percent_decode(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
            let high = digit(rest.next())?;
            let low = digit(rest.next())?;
            bytes.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

/// The socket path of a server address: an absolute path, or a
/// `unix://` URL of one.
#[must_use]
pub fn socket_path(address: &str) -> Option<std::path::PathBuf> {
    let path = match address.strip_prefix("unix://") {
        Some(rest) => percent_decode(rest)?,
        None => address.to_owned(),
    };
    let path = std::path::PathBuf::from(path);
    path.is_absolute().then_some(path)
}

#[cfg(unix)]
mod client {
    use std::collections::VecDeque;
    use std::io::{ErrorKind, Write as _};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use socket2::{Domain, SockAddr, Socket, Type};
    use tungstenite::client::IntoClientRequest as _;
    use tungstenite::http::HeaderValue;
    use tungstenite::protocol::WebSocketConfig;
    use tungstenite::protocol::frame::CloseFrame;
    use tungstenite::protocol::frame::coding::CloseCode;
    use tungstenite::{Message, WebSocket};

    use super::{
        API_REVISION, Change, Formatted, Size, StatusList, TERMINAL, changes, dimensions, failure,
        is_block_id, records, screen, socket_path, terminals,
    };
    use crate::provider::{
        Cancel, Descriptor, OpenGuard, Provider, ProviderError, ProviderEvent, Records, Session,
        bounded_label,
    };

    const PROTOCOL: &str = "rex.control.v1";

    /// The largest message accepted; the server sends at most 1 MiB.
    const MAX_MESSAGE: usize = 2 * 1024 * 1024;

    /// Events held while waiting for a reply. Past this the oldest are
    /// dropped and the status is read again.
    const MAX_QUEUED: usize = 4096;

    /// How long one read may block before checking for cancellation.
    const SLICE: Duration = Duration::from_millis(100);

    /// The most terminals a listing describes.
    const MAX_LISTED: usize = 256;

    /// The socket of an endpoint: empty or `default` is `REX_SERVER` when
    /// set, else the per-user default socket; otherwise an absolute path
    /// or a `unix://` URL.
    pub fn resolve_socket(endpoint: &str) -> Result<PathBuf, ProviderError> {
        if endpoint.is_empty() || endpoint == "default" {
            if let Some(server) = std::env::var("REX_SERVER")
                .ok()
                .filter(|server| !server.is_empty())
            {
                return socket_path(&server).ok_or_else(|| {
                    ProviderError::Config(format!(
                        "REX_SERVER {server:?} is not a Unix socket: set endpoint to the \
                         server's socket"
                    ))
                });
            }
            return default_socket();
        }
        socket_path(endpoint).ok_or_else(|| {
            ProviderError::Config(format!(
                "unknown Rex endpoint {endpoint:?}: use \"default\", an absolute socket path or \
                 a unix:// URL"
            ))
        })
    }

    /// Where a Rex server started by its own app or CLI listens.
    fn default_socket() -> Result<PathBuf, ProviderError> {
        let var = |name| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        if let Some(dir) = var("REX_RUNTIME_DIR") {
            return Ok(dir.join("server.sock"));
        }
        let home = || {
            var("HOME").ok_or_else(|| {
                ProviderError::Config("no HOME to find the Rex socket in".to_owned())
            })
        };
        if cfg!(target_os = "macos") {
            return Ok(home()?.join("Library/Application Support/rex/server.sock"));
        }
        if let Some(dir) = var("XDG_RUNTIME_DIR") {
            return Ok(dir.join("rex/server.sock"));
        }
        Ok(home()?.join(".local/state/rex/run/server.sock"))
    }

    fn unavailable(error: &std::io::Error) -> ProviderError {
        match error.kind() {
            ErrorKind::WouldBlock | ErrorKind::TimedOut => ProviderError::Unavailable("timeout"),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused => {
                ProviderError::Unavailable("connect-failed")
            }
            _ => ProviderError::Unavailable("closed"),
        }
    }

    /// Connect without waiting: a local listener accepts at once, and one
    /// too busy to is unavailable, so a connect never blocks shutdown.
    fn connect_now(socket: &Path) -> Result<UnixStream, ProviderError> {
        let address = SockAddr::unix(socket).map_err(|err| unavailable(&err))?;
        let attempt = Socket::new(Domain::UNIX, Type::STREAM, None)
            .and_then(|stream| stream.set_nonblocking(true).map(|()| stream))
            .map_err(|err| unavailable(&err))?;
        match attempt.connect(&address) {
            Ok(()) => {}
            Err(err)
                if err.kind() == ErrorKind::WouldBlock
                    || err.raw_os_error() == Some(libc::EINPROGRESS) =>
            {
                return Err(ProviderError::Unavailable("busy"));
            }
            Err(err) => return Err(unavailable(&err)),
        }
        attempt
            .set_nonblocking(false)
            .map_err(|err| unavailable(&err))?;
        Ok(UnixStream::from(OwnedFd::from(attempt)))
    }

    fn websocket_error(error: &tungstenite::Error, cancel: &Cancel) -> ProviderError {
        if cancel.is_cancelled() {
            return ProviderError::Cancelled;
        }
        match error {
            tungstenite::Error::Io(err) => unavailable(err),
            tungstenite::Error::Capacity(_) => ProviderError::Unavailable("too-large"),
            _ => ProviderError::Unavailable("closed"),
        }
    }

    /// One reply: the `seq` of the last event before it, and its result
    /// or error code.
    struct Reply {
        seq: u64,
        result: Result<Value, String>,
    }

    impl Reply {
        fn into<T: serde::de::DeserializeOwned>(self) -> Result<T, ProviderError> {
            let value = self.result.map_err(|code| failure(&code))?;
            serde_json::from_value(value)
                .map_err(|_invalid| ProviderError::Unavailable("bad-reply"))
        }
    }

    /// What a read from the control connection gave.
    enum Read {
        Timeout,
        Event,
        Reply(String, Reply),
    }

    /// A control connection that `cancel` shuts down while it is open.
    struct Control {
        socket: WebSocket<UnixStream>,
        _open: OpenGuard,
        next: u64,
        /// Events read while waiting for replies, with their `seq`.
        events: VecDeque<(u64, Value)>,
        /// Events were dropped from `events`.
        overflowed: bool,
    }

    impl Control {
        /// Connect, open the WebSocket and exchange hello and welcome, all
        /// within `timeout`.
        fn open(
            socket: &Path,
            timeout: Duration,
            cancel: &Arc<Cancel>,
        ) -> Result<Self, ProviderError> {
            let deadline = Instant::now() + timeout;
            let stream = connect_now(socket)?;
            let closer = stream.try_clone().map_err(|err| unavailable(&err))?;
            // Shut only the reading side, so a blocked read returns at once
            // and the close frame can still go out. A write is bounded by
            // its timeout.
            let open = cancel.open(Box::new(move || {
                // Already closed is fine: the reader sees the end either way.
                if let Err(err) = closer.shutdown(std::net::Shutdown::Read) {
                    drop(err);
                }
            }))?;
            stream
                .set_write_timeout(Some(timeout))
                .and_then(|()| stream.set_read_timeout(Some(timeout)))
                .map_err(|err| unavailable(&err))?;
            let mut request = "ws://localhost/api/control"
                .into_client_request()
                .map_err(|_invalid| ProviderError::Config("bad control request".to_owned()))?;
            request
                .headers_mut()
                .insert("Sec-WebSocket-Protocol", HeaderValue::from_static(PROTOCOL));
            let config = WebSocketConfig::default()
                .max_message_size(Some(MAX_MESSAGE))
                .max_frame_size(Some(MAX_MESSAGE));
            let (socket, _response) = tungstenite::client::client_with_config(
                request,
                stream,
                Some(config),
            )
            .map_err(|error| match error {
                tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))
                    if response.status() == 403 =>
                {
                    ProviderError::Config("the Rex server does not let this user in".to_owned())
                }
                tungstenite::HandshakeError::Failure(error) => websocket_error(&error, cancel),
                tungstenite::HandshakeError::Interrupted(_) => {
                    ProviderError::Unavailable("timeout")
                }
            })?;
            let mut control = Self {
                socket,
                _open: open,
                next: 0,
                events: VecDeque::new(),
                overflowed: false,
            };
            control.send(
                &json!({
                    "type": "hello",
                    "api_revision": API_REVISION,
                    "api_min_revision": API_REVISION,
                    "client": {
                        "kind": "other",
                        "name": "terminalsrc",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                }),
                cancel,
            )?;
            let welcome = control.message(deadline, cancel)?;
            match welcome {
                Some(welcome)
                    if welcome.get("type").and_then(Value::as_str) == Some("welcome")
                        && welcome.get("protocol").and_then(Value::as_str) == Some(PROTOCOL) =>
                {
                    Ok(control)
                }
                Some(_) => Err(ProviderError::Unavailable("bad-reply")),
                None => Err(ProviderError::Unavailable("timeout")),
            }
        }

        fn send(&mut self, message: &Value, cancel: &Cancel) -> Result<(), ProviderError> {
            self.socket
                .send(Message::text(message.to_string()))
                .map_err(|error| websocket_error(&error, cancel))
        }

        /// The next JSON message before `deadline`, or `None`.
        fn message(
            &mut self,
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<Option<Value>, ProviderError> {
            loop {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(None);
                };
                self.socket
                    .get_ref()
                    .set_read_timeout(Some(left.min(SLICE).max(Duration::from_millis(1))))
                    .map_err(|err| {
                        if cancel.is_cancelled() {
                            ProviderError::Cancelled
                        } else {
                            unavailable(&err)
                        }
                    })?;
                match self.socket.read() {
                    Ok(Message::Text(text)) => {
                        return serde_json::from_str(text.as_str())
                            .map(Some)
                            .map_err(|_invalid| ProviderError::Unavailable("bad-reply"));
                    }
                    Ok(Message::Close(frame)) => {
                        // 1008 before a welcome: no API revision in common.
                        return Err(match frame {
                            Some(frame) if u16::from(frame.code) == 1008 => {
                                if frame.reason.as_str().contains("revision") {
                                    ProviderError::Config(format!(
                                        "the Rex server does not speak control API revision \
                                         {API_REVISION}"
                                    ))
                                } else {
                                    ProviderError::Unavailable("closed")
                                }
                            }
                            _ => ProviderError::Unavailable("closed"),
                        });
                    }
                    Ok(Message::Binary(_)) => return Err(ProviderError::Unavailable("bad-reply")),
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                    Err(tungstenite::Error::Io(err)) if err.kind() == ErrorKind::Interrupted => {}
                    Err(tungstenite::Error::Io(err))
                        if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                            && !cancel.is_cancelled() => {}
                    Err(error) => return Err(websocket_error(&error, cancel)),
                }
            }
        }

        /// Read one message: hold an event, return a reply.
        fn read(&mut self, deadline: Instant, cancel: &Cancel) -> Result<Read, ProviderError> {
            let Some(message) = self.message(deadline, cancel)? else {
                return Ok(Read::Timeout);
            };
            let seq = message.get("seq").and_then(Value::as_u64).unwrap_or(0);
            match message.get("type").and_then(Value::as_str) {
                Some("event") => {
                    if self.events.len() >= MAX_QUEUED {
                        self.events.clear();
                        self.overflowed = true;
                    }
                    let payload = message.get("payload").cloned().unwrap_or(Value::Null);
                    self.events.push_back((seq, payload));
                    Ok(Read::Event)
                }
                Some("response") => {
                    let id = message
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let result = match message.get("error") {
                        Some(error) => Err(error
                            .get("code")
                            .and_then(Value::as_str)
                            .unwrap_or("internal")
                            .to_owned()),
                        None => Ok(message.get("payload").cloned().unwrap_or(Value::Null)),
                    };
                    Ok(Read::Reply(id, Reply { seq, result }))
                }
                // A newer server may send other messages.
                _ => Ok(Read::Event),
            }
        }

        /// Send requests together and wait for all their replies, in order.
        fn call(
            &mut self,
            requests: &[(String, Value)],
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<Vec<Reply>, ProviderError> {
            let first = self.next;
            for (method, payload) in requests {
                self.next += 1;
                let request = json!({
                    "type": "request",
                    "id": self.next.to_string(),
                    "method": method,
                    "payload": payload,
                });
                self.send(&request, cancel)?;
            }
            let mut replies: Vec<Option<Reply>> = requests.iter().map(|_| None).collect();
            while replies.iter().any(Option::is_none) {
                match self.read(deadline, cancel)? {
                    Read::Timeout => return Err(ProviderError::Unavailable("timeout")),
                    Read::Event => {}
                    Read::Reply(id, reply) => {
                        let index = id
                            .parse::<u64>()
                            .ok()
                            .and_then(|id| id.checked_sub(first + 1))
                            .and_then(|index| usize::try_from(index).ok());
                        if let Some(slot) = index.and_then(|index| replies.get_mut(index)) {
                            *slot = Some(reply);
                        }
                    }
                }
            }
            Ok(replies.into_iter().flatten().collect())
        }

        fn call_one(
            &mut self,
            method: &str,
            payload: Value,
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<Reply, ProviderError> {
            self.call(&[(method.to_owned(), payload)], deadline, cancel)?
                .pop()
                .ok_or(ProviderError::Unavailable("bad-reply"))
        }
    }

    impl Drop for Control {
        fn drop(&mut self) {
            // A close frame ends the client at once; without one the
            // server keeps it attached for a minute. Best effort.
            let closed = self
                .socket
                .get_ref()
                .set_write_timeout(Some(Duration::from_millis(100)))
                .map_err(tungstenite::Error::Io)
                .and_then(|()| {
                    if self.socket.can_write() {
                        self.socket
                            .close(Some(CloseFrame {
                                code: CloseCode::Normal,
                                reason: "".into(),
                            }))
                            .and_then(|()| self.socket.flush())
                    } else {
                        // The reading side was shut or reset: send the
                        // frame by hand, masked as a client must (a zero
                        // key), with status 1000.
                        self.socket
                            .get_mut()
                            .write_all(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xE8])
                            .map_err(tungstenite::Error::Io)
                    }
                });
            if let Err(err) = closed {
                drop(err);
            }
        }
    }

    fn block_method(method: &str) -> String {
        format!("{TERMINAL}.{method}")
    }

    fn block_call(session_id: &str, block_id: &str, args: &Value) -> Value {
        json!({"session_id": session_id, "block_id": block_id, "args": args})
    }

    /// A Rex server and one terminal block on it.
    pub struct Rex {
        socket: PathBuf,
        block_id: String,
        timeout: Duration,
    }

    impl Rex {
        /// An empty `block_id` can only list.
        pub fn new(
            endpoint: &str,
            block_id: &str,
            timeout: Duration,
        ) -> Result<Self, ProviderError> {
            if !block_id.is_empty() && !is_block_id(block_id) {
                return Err(ProviderError::Config(format!(
                    "{block_id:?} is not a Rex block ID: use the full ID, such as \
                     block:01a2…, not a label"
                )));
            }
            Ok(Self {
                socket: resolve_socket(endpoint)?,
                block_id: block_id.to_owned(),
                timeout,
            })
        }
    }

    impl Provider for Rex {
        fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
            if self.block_id.is_empty() {
                return Err(ProviderError::Config("no terminal-id selected".to_owned()));
            }
            let deadline = Instant::now() + self.timeout;
            let mut control = Control::open(&self.socket, self.timeout, cancel)?;
            // A full block ID names the session that holds it, wherever
            // the block has moved; never a label.
            let resolved: Value = control
                .call_one(
                    "target.resolve",
                    json!({"kinds": ["session"], "queries": [self.block_id]}),
                    deadline,
                    cancel,
                )?
                .into()?;
            let result = resolved
                .get("results")
                .and_then(|results| results.get(0))
                .unwrap_or(&Value::Null);
            if result.get("status").and_then(Value::as_str) != Some("resolved") {
                return Err(ProviderError::Gone("not-found"));
            }
            let session_id = result
                .get("target")
                .and_then(|target| target.get("session_id"))
                .and_then(Value::as_str)
                .ok_or(ProviderError::Unavailable("bad-reply"))?
                .to_owned();
            let attach = json!({"session_id": session_id});
            control
                .call_one("session.attach", attach, deadline, cancel)?
                .into::<Value>()?;
            let described: Value = control
                .call_one(
                    "session.describe_block",
                    json!({"session_id": session_id, "block_id": self.block_id}),
                    deadline,
                    cancel,
                )?
                .into()?;
            let creator = described
                .get("block")
                .unwrap_or(&described)
                .get("creator_name")
                .and_then(Value::as_str);
            if creator != Some(TERMINAL) {
                return Err(ProviderError::Config(format!(
                    "Rex block {} is not a terminal",
                    self.block_id
                )));
            }
            let mut session = RexSession {
                control,
                session_id,
                block_id: self.block_id.clone(),
                timeout: self.timeout,
                after: 0,
                records: Records::new(),
                ready: Vec::new(),
                resized: false,
            };
            session.ready = session.read_status(cancel)?;
            Ok(Box::new(session))
        }

        fn list(&self, timeout: Duration) -> Result<Vec<Descriptor>, ProviderError> {
            let cancel = Arc::new(Cancel::default());
            let deadline = Instant::now() + timeout;
            let mut control = Control::open(&self.socket, timeout, &cancel)?;
            let sessions: Value = control
                .call_one(
                    "session.attach_all",
                    json!({"event_scope": "session"}),
                    deadline,
                    &cancel,
                )?
                .into()?;
            let mut blocks = Vec::new();
            for session in sessions
                .get("sessions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let Some(session_id) = session.get("session_id").and_then(Value::as_str) else {
                    continue;
                };
                let list: Value = control
                    .call_one(
                        "session.list_blocks",
                        json!({"session_id": session_id}),
                        deadline,
                        &cancel,
                    )?
                    .into()?;
                blocks.extend(
                    terminals(&list)
                        .into_iter()
                        .map(|(block_id, label)| (session_id.to_owned(), block_id, label)),
                );
            }
            blocks.truncate(MAX_LISTED);
            let mut listed = Vec::with_capacity(blocks.len());
            for (session_id, block_id, label) in blocks {
                let call = |method: &str| {
                    (
                        block_method(method),
                        block_call(&session_id, &block_id, &json!({})),
                    )
                };
                let requests = [call("size"), call("program_status")];
                let mut replies = control.call(&requests, deadline, &cancel)?.into_iter();
                let (Some(size), Some(status)) = (replies.next(), replies.next()) else {
                    continue;
                };
                // A block that closed meanwhile is left out.
                let Ok(size) = size.into::<Size>() else {
                    continue;
                };
                let (columns, rows) = dimensions(&size);
                let first = status.into::<StatusList>().ok().and_then(|list| {
                    let records = records(&list);
                    records
                        .get(&None)
                        .or_else(|| records.values().next())
                        .cloned()
                });
                listed.push(Descriptor {
                    id: block_id,
                    label: bounded_label(&label),
                    app: first.as_ref().and_then(|record| record.app.clone()),
                    status: first.map(|record| record.status),
                    columns,
                    rows,
                });
            }
            Ok(listed)
        }
    }

    struct RexSession {
        control: Control,
        session_id: String,
        block_id: String,
        timeout: Duration,
        /// Events at or below this `seq` are in the last status read.
        after: u64,
        /// The record set as last reported.
        records: Records,
        /// Events from connecting, for the first poll.
        ready: Vec<ProviderEvent>,
        /// The terminal changed size since the last read began.
        resized: bool,
    }

    impl RexSession {
        fn status(
            &mut self,
            id: Option<String>,
            record: Option<super::ProgramRecord>,
        ) -> ProviderEvent {
            match &record {
                Some(record) => {
                    self.records.insert(id.clone(), record.clone());
                }
                None => {
                    self.records.remove(&id);
                }
            }
            ProviderEvent::Status { id, record }
        }

        /// Read every record afresh and report how they changed.
        fn read_status(
            &mut self,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            let deadline = Instant::now() + self.timeout;
            let reply = self.control.call_one(
                &block_method("program_status"),
                block_call(&self.session_id, &self.block_id, &json!({})),
                deadline,
                cancel,
            )?;
            let seq = reply.seq;
            let fresh: Records = records(&reply.into::<StatusList>()?);
            // Events up to the reply are in it.
            self.after = self.after.max(seq);
            self.control.events.retain(|(seq, _)| *seq > self.after);
            self.control.overflowed = false;
            let gone: Vec<Option<String>> = self
                .records
                .keys()
                .filter(|id| !fresh.contains_key(*id))
                .cloned()
                .collect();
            let mut events: Vec<ProviderEvent> =
                gone.into_iter().map(|id| self.status(id, None)).collect();
            for (id, record) in fresh {
                if self.records.get(&id) != Some(&record) {
                    events.push(self.status(id, Some(record)));
                }
            }
            Ok(events)
        }

        /// Apply the events held so far, in order.
        fn take_events(
            &mut self,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            let mut events = Vec::new();
            if self.control.overflowed {
                // A dropped event may have been a resize.
                self.resized = true;
                events.extend(self.read_status(cancel)?);
            }
            while let Some((seq, event)) = self.control.events.pop_front() {
                if seq != 0 && seq <= self.after {
                    continue;
                }
                for change in changes(&event, &self.session_id, &self.block_id) {
                    match change {
                        Change::Status { id, record } => events.push(self.status(id, record)),
                        Change::Removed(reason) => {
                            events.push(ProviderEvent::Removed(reason));
                            return Ok(events);
                        }
                        Change::Lost(reason) => return Err(ProviderError::Unavailable(reason)),
                        Change::Gap => {
                            // The read skips held events, a resize among them.
                            self.resized = true;
                            events.extend(self.read_status(cancel)?);
                        }
                        Change::Resized => self.resized = true,
                    }
                }
            }
            Ok(events)
        }
    }

    impl Session for RexSession {
        fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
            let deadline = Instant::now() + self.timeout;
            let call = |method: &str, args: &Value| {
                (
                    block_method(method),
                    block_call(&self.session_id, &self.block_id, args),
                )
            };
            let requests = [
                call("size", &json!({})),
                call("format", &json!({"format": "vt"})),
            ];
            let mut events = std::mem::take(&mut self.ready);
            events.extend(self.take_events(cancel)?);
            if matches!(events.last(), Some(ProviderEvent::Removed(_))) {
                return Ok(events);
            }
            self.resized = false;
            let replies = self.control.call(&requests, deadline, cancel);
            // Events first: a closed block explains a failed read.
            events.extend(self.take_events(cancel)?);
            if matches!(events.last(), Some(ProviderEvent::Removed(_))) {
                return Ok(events);
            }
            let mut replies = replies?.into_iter();
            let (Some(size), Some(formatted)) = (replies.next(), replies.next()) else {
                return Err(ProviderError::Unavailable("bad-reply"));
            };
            let (columns, rows) = dimensions(&size.into::<Size>()?);
            let formatted = formatted.into::<Formatted>()?;
            // The two run side by side; a resize between them would cut
            // the screen at the wrong row. Read again next time.
            if self.resized {
                return Ok(events);
            }
            events.push(ProviderEvent::Screen(screen(
                &formatted.content,
                columns,
                rows,
            )));
            Ok(events)
        }

        fn wait(
            &mut self,
            deadline: Instant,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            // Return with the first change, so it reaches the element at
            // once rather than at the next read.
            let mut events = std::mem::take(&mut self.ready);
            loop {
                events.extend(self.take_events(cancel)?);
                if !events.is_empty() {
                    return Ok(events);
                }
                match self.control.read(deadline, cancel)? {
                    Read::Timeout => {
                        return if cancel.is_cancelled() {
                            Err(ProviderError::Cancelled)
                        } else {
                            Ok(Vec::new())
                        };
                    }
                    // No request is waiting: a late reply is dropped.
                    Read::Event | Read::Reply(..) => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/rex");
    const SESSION: &str = "session:01a27768-570e-79df-9ece-fcf7e31b79eb";
    const BLOCK: &str = "block:01a27768-570e-7a8b-b815-fe09e23296a1";

    fn fixture(name: &str) -> Value {
        let text = std::fs::read_to_string(format!("{FIXTURES}/{name}")).expect("fixture");
        serde_json::from_str(&text).expect("json")
    }

    #[test]
    fn the_screen_is_the_last_rows() {
        let content = "old 1\r\nold 2\r\ntop\r\n\r\n\x1b[0m\x1b[31mred\x1b[0m";
        let screen = screen(content, 10, 3);
        assert_eq!(screen.row_text(0), "top");
        assert_eq!(screen.row_text(1), "");
        assert_eq!(screen.row_text(2), "red");
        let screen = super::screen("only\r\nrows", 10, 4);
        assert_eq!(screen.row_text(0), "only", "fewer lines than rows");
        assert_eq!(screen.rows(), 4);
    }

    #[test]
    fn block_ids_are_full_ids() {
        assert!(is_block_id("block:01a2775e-c52b-750c-b673-c0a886f42dde"));
        for bad in [
            "",
            "shell",
            "block:",
            "block:xyz",
            "window:01a2",
            "01a2775e",
            "block:-",
            "block:01a2",
            "block:01a2775e-c52b-750c-b673-c0a886f42ddx",
            "block:01a2775e-c52b-750c-b673-c0a886f42dde-0000",
        ] {
            assert!(!is_block_id(bad), "{bad}");
        }
    }

    #[test]
    fn addresses_are_unix_sockets() {
        assert_eq!(
            socket_path("unix:///Users/x/Library/Application%20Support/rex/server.sock"),
            Some("/Users/x/Library/Application Support/rex/server.sock".into())
        );
        assert_eq!(
            socket_path("/run/rex/server.sock"),
            Some("/run/rex/server.sock".into())
        );
        assert_eq!(socket_path("devbox:7000"), None);
        assert_eq!(socket_path("unix://relative"), None);
        assert_eq!(socket_path("unix:///bad%2"), None);
    }

    #[test]
    fn records_keep_no_text_and_bound_progress() {
        let list: StatusList = serde_json::from_value(serde_json::json!({"records": [
            {"state": "working", "progress": 150, "app": "demo",
             "title": "private", "msg": "cHJpdmF0ZQ==", "updated_at": "x"},
            {"id": "build", "state": "blocked", "kind": "auth", "updated_at": "x"},
            {"id": "build/test", "state": "paused", "kind": "later", "updated_at": "x"},
        ]}))
        .expect("list");
        let records = records(&list);
        let root = records.get(&None).expect("root");
        assert_eq!(
            (root.status, root.app.as_deref(), root.progress),
            (Status::Working, Some("demo"), Some(100))
        );
        let build = records.get(&Some("build".to_owned())).expect("build");
        assert_eq!(
            (build.status, build.kind),
            (Status::Blocked, Some(Kind::Auth))
        );
        let test = records.get(&Some("build/test".to_owned())).expect("test");
        assert_eq!(
            (test.status, test.kind),
            (Status::Idle, None),
            "unknown values"
        );
        assert!(!format!("{records:?}").contains("private"));
    }

    #[test]
    fn events_change_only_their_block() {
        let (session, block) = (SESSION, BLOCK);
        let lines = std::fs::read_to_string(format!("{FIXTURES}/events.jsonl")).expect("events");
        let seen: Vec<Change> = lines
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("event"))
            .flat_map(|message| changes(message.get("payload").expect("payload"), session, block))
            .collect();
        let status = |id: Option<&str>, state| Change::Status {
            id: id.map(str::to_owned),
            record: state,
        };
        let working = ProgramRecord {
            status: Status::Working,
            app: Some("demo".to_owned()),
            progress: Some(10),
            kind: None,
        };
        let auth = ProgramRecord {
            status: Status::Blocked,
            app: None,
            progress: None,
            kind: Some(Kind::Auth),
        };
        let test = ProgramRecord {
            status: Status::Working,
            app: None,
            progress: None,
            kind: None,
        };
        let done = ProgramRecord {
            status: Status::Done,
            app: Some("demo".to_owned()),
            progress: None,
            kind: None,
        };
        assert_eq!(
            seen,
            [
                status(None, Some(working)),
                status(Some("build"), Some(auth)),
                status(Some("build/test"), Some(test)),
                status(Some("build"), None),
                status(Some("build/test"), None),
                status(None, None),
                status(None, Some(done)),
                Change::Removed("exited"),
            ]
        );
        let other = changes(
            &fixture("event-block-closed.json"),
            session,
            "block:01a27762-0000-0000-0000-000000000000",
        );
        assert!(other.is_empty(), "another block's close");
    }

    #[test]
    fn a_closed_block_ends_unless_the_server_stops() {
        let (session, block) = (SESSION, BLOCK);
        let closed = |reason: &str| {
            let mut event = fixture("event-block-closed.json");
            event["payload"]["event"]["payload"]["reason"] = Value::from(reason);
            changes(&event, session, block)
        };
        assert_eq!(closed("exit"), [Change::Removed("exited")]);
        assert_eq!(closed("request"), [Change::Removed("closed")]);
        assert_eq!(closed("session"), [Change::Lost("closed")]);
        assert_eq!(closed("later"), [Change::Removed("closed")]);
        let mut event = fixture("event-block-closed.json");
        if let Some(fields) = event["payload"]["event"]["payload"].as_object_mut() {
            fields.remove("reason");
        }
        assert_eq!(changes(&event, session, block), [Change::Lost("closed")]);
        let destroyed = serde_json::json!({
            "type": "session_destroyed", "payload": {"session_id": session}
        });
        assert_eq!(
            changes(&destroyed, session, block),
            [Change::Lost("closed")]
        );
        let dropped = serde_json::json!({
            "type": "event_dropped",
            "payload": {"event_type": "block_event", "session_id": session, "block_id": block, "size": 2_000_000}
        });
        assert_eq!(changes(&dropped, session, block), [Change::Gap]);
    }

    #[test]
    fn failures_map_to_provider_errors() {
        assert_eq!(
            failure("not_found"),
            ProviderError::Unavailable("not-found")
        );
        assert_eq!(
            failure("too_large"),
            ProviderError::Unavailable("too-large")
        );
        assert!(matches!(failure("bad_request"), ProviderError::Config(_)));
        assert_eq!(
            failure("internal"),
            ProviderError::Unavailable("error-reply")
        );
    }

    #[test]
    fn listings_take_terminal_blocks() {
        let found = terminals(&fixture("session-list-blocks.json"));
        assert_eq!(
            found,
            [
                (BLOCK.to_owned(), "build".to_owned()),
                (
                    "block:01a27768-759b-7328-a98b-b8ae2404389c".to_owned(),
                    "shell".to_owned()
                ),
                (
                    "block:01a27768-8000-7000-8000-000000000001".to_owned(),
                    "detached".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn long_record_ids_stay_apart() {
        let base = "a".repeat(32);
        let long = format!("{base}/{base}/{base}");
        let list: StatusList = serde_json::from_value(serde_json::json!({"records": [
            {"id": format!("{long}/x"), "state": "blocked", "kind": "auth", "updated_at": "x"},
            {"id": format!("{long}/y"), "state": "working", "updated_at": "x"},
        ]}))
        .expect("list");
        let records = records(&list);
        assert_eq!(records.len(), 2);
        let auth = records.get(&Some(format!("{long}/x"))).expect("auth");
        assert_eq!(auth.kind, Some(Kind::Auth));
    }

    #[test]
    fn a_resize_is_noticed() {
        let event = serde_json::json!({"type": "session_event", "payload": {
            "session_id": SESSION,
            "event": {"type": "block_event", "payload": {
                "block_id": BLOCK, "creator_name": TERMINAL, "name": "size_changed",
                "payload": {"columns": 100, "rows": 30}}}}});
        assert_eq!(changes(&event, SESSION, BLOCK), [Change::Resized]);
    }
}
