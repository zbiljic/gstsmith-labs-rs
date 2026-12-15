//! Herdr Core (`hc`): terminals the core runs, read through its socket.
//!
//! The socket speaks JSON-RPC 2.0, one JSON line per message, until a
//! `hello` with `framed: true` switches a connection to frames: a channel
//! (u32, little-endian), a kind (u8) and a length (u32, little-endian).
//! Channel 0 carries JSON-RPC; `terminal.attach` opens another for one
//! terminal's output. An observing attach never types, and its first paint
//! is the whole screen as escape sequences, in the same form as Herdr's
//! `pane.read`. It leaves the size of a terminal a person is attached to
//! alone, but gives one nobody is attached to the core's headless size,
//! even one started with a size of its own. Each read is such an attach,
//! closed after the paint, and becomes a fresh grid; nothing is carried
//! from one read to the next. Program records follow a held
//! `events.subscribe` on a plain connection. Only read-only methods are used.
//!
//! The frame layout and the end of a paint are not in the core's schema:
//! they were read from the wire. A paint ends with a cursor position, an
//! SGR reset and `CSI ? 9001 l`, then the root OSC 7501 record when the
//! program reported one; without that trailer, a short quiet gap ends it.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{Kind, ProgramRecord, ProviderError, Records, Status, bounded_label, record_id};
use crate::screen::{MAX_COLUMNS, MAX_ROWS, Screen};

#[cfg(unix)]
pub use client::{HerdrCore, resolve_socket};

/// The protocol generation this client speaks.
pub const GENERATION: u32 = 1;

/// Frame kinds seen on the wire.
pub const DATA: u8 = 0;
pub const CREDIT: u8 = 1;
pub const CLOSE: u8 = 2;

/// The bytes before a frame's payload.
pub const HEADER: usize = 9;

#[derive(Debug, Deserialize)]
pub struct Reply<T> {
    pub result: Option<T>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorBody {
    #[serde(default)]
    pub data: Option<ErrorData>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorData {
    pub kind: String,
}

/// One OSC 7501 record as the core reports it. Its title and message are
/// not read.
#[derive(Clone, Debug, Deserialize)]
pub struct HcRecord {
    pub state: String,
    #[serde(default)]
    pub app: Option<String>,
    #[serde(default)]
    pub progress: Option<u64>,
    #[serde(default)]
    pub kind: Option<String>,
}

/// The facts of a terminal that this crate reads.
#[derive(Clone, Debug, Deserialize)]
pub struct Terminal {
    /// `t7`: this terminal for as long as the core lives.
    pub address: String,
    /// When it started: with the address, which terminal this is.
    pub created_ms: u64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub cols: u32,
    #[serde(default)]
    pub rows: u32,
    /// `live`, `finished` and others.
    pub state: String,
    /// Why a finished terminal ended.
    #[serde(default)]
    pub reason: Option<String>,
    /// The root record.
    #[serde(default)]
    pub status: Option<HcRecord>,
    /// The other records by ID.
    #[serde(default)]
    pub records: Option<BTreeMap<String, HcRecord>>,
}

#[derive(Debug, Deserialize)]
pub struct ListResult {
    pub terminals: Vec<Terminal>,
}

#[derive(Debug, Deserialize)]
pub struct AttachResult {
    pub channel: u32,
    pub terminal: Terminal,
}

#[derive(Debug, Deserialize)]
pub struct SubscribeResult {
    pub seq: u64,
    pub terminals: Vec<Terminal>,
}

/// Decode a reply into its result, mapping the core's error kinds.
pub fn result<T: serde::de::DeserializeOwned>(message: &[u8]) -> Result<T, ProviderError> {
    let reply: Reply<T> = serde_json::from_slice(message)
        .map_err(|_invalid| ProviderError::Unavailable("bad-reply"))?;
    if let Some(error) = reply.error {
        let kind = error.data.map(|data| data.kind).unwrap_or_default();
        return Err(failure(&kind));
    }
    reply.result.ok_or(ProviderError::Unavailable("bad-reply"))
}

/// A failed request by its error kind.
#[must_use]
pub fn failure(kind: &str) -> ProviderError {
    match kind {
        "not_found" => ProviderError::Gone("not-found"),
        "finished" => ProviderError::Gone("finished"),
        "invalid_params" | "needs_framed" | "unsupported_generation" | "method_not_found" => {
            ProviderError::Config(format!("Herdr Core rejected a request: {kind}"))
        }
        "unavailable" => ProviderError::Unavailable("unavailable"),
        _ => ProviderError::Unavailable("error-reply"),
    }
}

/// A record in this crate's terms. A state this crate does not know is
/// `idle`, as OSC 7501 asks.
#[must_use]
pub fn record(record: &HcRecord) -> ProgramRecord {
    ProgramRecord {
        status: Status::parse(&record.state).unwrap_or(Status::Idle),
        app: record.app.as_deref().and_then(bounded_label),
        progress: record
            .progress
            .map(|progress| u8::try_from(progress.min(100)).unwrap_or(100)),
        kind: record.kind.as_deref().and_then(Kind::parse),
    }
}

/// The complete record set: the root record and the others by ID.
#[must_use]
pub fn records(status: Option<&HcRecord>, others: Option<&BTreeMap<String, HcRecord>>) -> Records {
    let mut set: Records = others
        .into_iter()
        .flatten()
        .filter_map(|(id, reported)| Some((Some(record_id(Some(id))?), record(reported))))
        .collect();
    if let Some(status) = status {
        set.insert(None, record(status));
    }
    set
}

/// The record set in a terminal's facts.
#[must_use]
pub fn terminal_records(terminal: &Terminal) -> Records {
    records(terminal.status.as_ref(), terminal.records.as_ref())
}

/// The grid size of a terminal.
#[must_use]
pub fn dimensions(terminal: &Terminal) -> (u16, u16) {
    let clamp = |value: u32, max: u16| u16::try_from(value).unwrap_or(max).clamp(1, max);
    (
        clamp(terminal.cols, MAX_COLUMNS),
        clamp(terminal.rows, MAX_ROWS),
    )
}

/// A first paint decoded into a grid of the terminal's size.
#[must_use]
pub fn screen(paint: &[u8], columns: u16, rows: u16) -> Screen {
    Screen::decode(&String::from_utf8_lossy(paint), columns, rows)
}

/// One frame, ready to write.
#[must_use]
pub fn frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut bytes = Vec::with_capacity(HEADER + payload.len());
    bytes.extend_from_slice(&channel.to_le_bytes());
    bytes.push(kind);
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(payload);
    bytes
}

/// The channel, kind and payload length at the start of `bytes`, once
/// its header has arrived.
#[must_use]
pub fn header(bytes: &[u8]) -> Option<(u32, u8, usize)> {
    let channel = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let kind = *bytes.get(4)?;
    let length = u32::from_le_bytes(bytes.get(5..HEADER)?.try_into().ok()?);
    Some((channel, kind, usize::try_from(length).ok()?))
}

/// The end of a first paint in `data`, once it has all arrived: after its
/// trailer, a cursor position, `CSI 0 m` and `CSI ? 9001 l`, and the OSC
/// 7501 record that may follow it.
#[must_use]
pub fn paint_end(data: &[u8]) -> Option<usize> {
    const TRAILER: &[u8] = b"\x1b[0m\x1b[?9001l";
    const STATUS: &[u8] = b"\x1b]7501;";
    // `CSI row ; column H` just before.
    let positioned = |before: &[u8]| {
        let Some(rest) = before.strip_suffix(b"H") else {
            return false;
        };
        let digits = rest
            .iter()
            .rev()
            .take_while(|byte| byte.is_ascii_digit() || **byte == b';')
            .count();
        rest.get(..rest.len() - digits)
            .is_some_and(|start| start.ends_with(b"\x1b["))
    };
    let end = data
        .windows(TRAILER.len())
        .enumerate()
        .find(|(at, window)| *window == TRAILER && data.get(..*at).is_some_and(positioned))?
        .0
        + TRAILER.len();
    let rest = data.get(end..).unwrap_or_default();
    if rest.len() < STATUS.len() && STATUS.starts_with(rest) {
        // Maybe the start of a record: wait for more.
        return (rest.is_empty()).then_some(end);
    }
    if !rest.starts_with(STATUS) {
        return Some(end);
    }
    // The record ends with BEL or ST.
    rest.iter()
        .enumerate()
        .find_map(|(at, byte)| match byte {
            0x07 => Some(at + 1),
            b'\\' if at > 0 && rest.get(at - 1) == Some(&0x1b) => Some(at + 1),
            _ => None,
        })
        .map(|length| end + length)
}

/// The reason a finished terminal ended with, as a short code: its
/// program exited, it was killed, or the core stopped or lost it.
#[must_use]
pub fn ended(reason: Option<&str>) -> &'static str {
    match reason {
        Some("exited") => "exited",
        Some("killed") => "closed",
        _ => "stopped",
    }
}

/// What one event means for the terminal at `address`.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    /// The complete record set now.
    Records(Records),
    /// The terminal is gone for good; the reason is a short code.
    Removed(&'static str),
    /// The program was lost or the core stops: connect again to find out
    /// what is left.
    Lost(&'static str),
    /// Events were missed: subscribe again.
    Gap,
}

/// The change one notification line makes to the terminal at `address`,
/// with its `seq` when it has one. Everything else is ignored.
#[must_use]
pub fn change(message: &serde_json::Value, address: &str) -> Option<(u64, Change)> {
    let text = |value: &serde_json::Value, field: &str| {
        value
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let params = message.get("params").unwrap_or(&serde_json::Value::Null);
    match text(message, "method").as_deref() {
        Some("missed") => return Some((0, Change::Gap)),
        Some("event") => {}
        _ => return None,
    }
    if text(params, "terminal").as_deref() != Some(address) {
        return None;
    }
    let seq = params
        .get("seq")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let data = params.get("data").unwrap_or(&serde_json::Value::Null);
    let change = match text(params, "type").as_deref() {
        Some("status") => {
            let status = data
                .get("status")
                .filter(|status| !status.is_null())
                .cloned()
                .map(serde_json::from_value::<HcRecord>);
            let others = data
                .get("records")
                .filter(|records| !records.is_null())
                .cloned()
                .map(serde_json::from_value::<BTreeMap<String, HcRecord>>);
            match (status.transpose(), others.transpose()) {
                (Ok(status), Ok(others)) => {
                    Change::Records(records(status.as_ref(), others.as_ref()))
                }
                // A record set that cannot be read: read it again.
                _ => Change::Gap,
            }
        }
        Some("finished") => match ended(text(data, "reason").as_deref()) {
            // A stop or a lost holder may leave a kept terminal pending:
            // connect again to find out.
            "stopped" => Change::Lost("stopped"),
            reason => Change::Removed(reason),
        },
        Some("removed") => Change::Removed("closed"),
        Some("lost") => Change::Lost("lost"),
        _ => return None,
    };
    Some((seq, change))
}

#[cfg(unix)]
mod client {
    use std::collections::HashMap;
    use std::io::{ErrorKind, Read as _, Write as _};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use socket2::{Domain, SockAddr, Socket, Type};

    use super::{
        AttachResult, CLOSE, CREDIT, Change, DATA, GENERATION, HEADER, ListResult, SubscribeResult,
        Terminal, change, dimensions, ended, frame, header, paint_end, result, screen,
        terminal_records,
    };
    use crate::provider::{
        Cancel, Descriptor, Kind, OpenGuard, Provider, ProviderError, ProviderEvent, Records,
        Session, Status, bounded_label,
    };

    /// The longest JSON line or frame accepted.
    const MAX_MESSAGE: usize = 8 * 1024 * 1024;

    /// The longest first paint accepted.
    const MAX_PAINT: usize = 16 * 1024 * 1024;

    /// A paint without its usual trailer ends after this long without a
    /// frame.
    const QUIET: Duration = Duration::from_millis(50);

    /// How long one wait on the subscription may block before checking
    /// the deadline.
    const SLICE: Duration = Duration::from_millis(100);

    /// A subscription that closes again sooner than this after the last
    /// resubscription counts as a lost connection.
    const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(1);

    /// The socket of an endpoint: empty or `default` is `HC_SOCKET` when
    /// set, else the socket of the session in `HC_SESSION` (`default`
    /// when unset) in the per-user state folder; otherwise an absolute
    /// socket path.
    pub fn resolve_socket(endpoint: &str) -> Result<PathBuf, ProviderError> {
        let var = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        if endpoint.is_empty() || endpoint == "default" {
            if let Some(socket) = var("HC_SOCKET").map(PathBuf::from) {
                if socket.is_absolute() {
                    return Ok(socket);
                }
                return Err(ProviderError::Config(format!(
                    "HC_SOCKET {} is not an absolute path: set endpoint to the socket",
                    socket.display()
                )));
            }
            let session = var("HC_SESSION")
                .and_then(|session| session.into_string().ok())
                .unwrap_or_else(|| "default".to_owned());
            if session.contains(['/', '\\']) || session.starts_with('.') {
                return Err(ProviderError::Config(format!(
                    "HC_SESSION {session:?} is not a session name"
                )));
            }
            let state = match var("XDG_STATE_HOME").map(PathBuf::from) {
                Some(state) if state.is_absolute() => state,
                _ => Path::new(&var("HOME").ok_or_else(|| {
                    ProviderError::Config("no HOME to find the Herdr Core socket in".to_owned())
                })?)
                .join(".local/state"),
            };
            let folder = state.join("herdr-core").join(&session);
            // The running core names its socket in its lock file.
            let locked = std::fs::read_to_string(folder.join("core.lock"))
                .ok()
                .map(|text| PathBuf::from(text.trim()))
                .filter(|path| path.is_absolute());
            return Ok(locked.unwrap_or_else(|| folder.join(format!("{session}.sock"))));
        }
        let path = Path::new(endpoint);
        if path.is_absolute() {
            Ok(path.to_owned())
        } else {
            Err(ProviderError::Config(format!(
                "unknown Herdr Core endpoint {endpoint:?}: use \"default\" or an absolute \
                 socket path"
            )))
        }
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

    /// A connection that `cancel` shuts down while it is open. Bytes read
    /// but not yet used stay in `buffer`.
    struct Connection {
        stream: UnixStream,
        buffer: Vec<u8>,
        next_id: u64,
        _open: OpenGuard,
    }

    impl Connection {
        fn open(
            socket: &Path,
            timeout: Duration,
            cancel: &Arc<Cancel>,
        ) -> Result<Self, ProviderError> {
            Self::wrap(connect_now(socket)?, timeout, cancel)
        }

        fn wrap(
            stream: UnixStream,
            timeout: Duration,
            cancel: &Arc<Cancel>,
        ) -> Result<Self, ProviderError> {
            let closer = stream.try_clone().map_err(|err| unavailable(&err))?;
            let open = cancel.open(Box::new(move || {
                // Already closed is fine: the reader sees the end either way.
                if let Err(err) = closer.shutdown(std::net::Shutdown::Both) {
                    drop(err);
                }
            }))?;
            stream
                .set_write_timeout(Some(timeout))
                .map_err(|err| unavailable(&err))?;
            Ok(Self {
                stream,
                buffer: Vec::new(),
                next_id: 1,
                _open: open,
            })
        }

        fn failed(error: &std::io::Error, cancel: &Cancel) -> ProviderError {
            if cancel.is_cancelled() {
                ProviderError::Cancelled
            } else {
                unavailable(error)
            }
        }

        fn write(&mut self, bytes: &[u8], cancel: &Cancel) -> Result<(), ProviderError> {
            self.stream
                .write_all(bytes)
                .map_err(|err| Self::failed(&err, cancel))
        }

        fn request(&mut self, method: &str, params: &Value) -> (u64, Vec<u8>) {
            let id = self.next_id;
            self.next_id += 1;
            let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
            (id, message.to_string().into_bytes())
        }

        /// Read more bytes into `buffer` until `deadline`, and at least
        /// what has already arrived when it has passed: false when none
        /// came.
        fn fill(&mut self, deadline: Instant, cancel: &Cancel) -> Result<bool, ProviderError> {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if let Err(err) = self
                    .stream
                    .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                {
                    // macOS refuses a read timeout once the peer has
                    // closed; a closed peer never blocks a read: read on.
                    if err.kind() != ErrorKind::InvalidInput {
                        return Err(Self::failed(&err, cancel));
                    }
                }
                let mut chunk = [0_u8; 16 * 1024];
                match self.stream.read(&mut chunk) {
                    Ok(0) => {
                        return Err(if cancel.is_cancelled() {
                            ProviderError::Cancelled
                        } else {
                            ProviderError::Unavailable("closed")
                        });
                    }
                    Ok(read) => {
                        self.buffer
                            .extend_from_slice(chunk.get(..read).unwrap_or_default());
                        return Ok(true);
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err)
                        if !cancel.is_cancelled()
                            && matches!(
                                err.kind(),
                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                            ) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => return Err(Self::failed(&err, cancel)),
                }
            }
        }

        /// The next JSON line, or `None` when `deadline` passes first.
        fn line(
            &mut self,
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<Option<Vec<u8>>, ProviderError> {
            loop {
                if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                    let line: Vec<u8> = self.buffer.drain(..=end).collect();
                    return Ok(Some(line));
                }
                if self.buffer.len() > MAX_MESSAGE {
                    return Err(ProviderError::Unavailable("bad-reply"));
                }
                if !self.fill(deadline, cancel)? || Instant::now() >= deadline {
                    return Ok(self.buffered_line());
                }
            }
        }

        /// The next JSON line already read, if whole.
        fn buffered_line(&mut self) -> Option<Vec<u8>> {
            let end = self.buffer.iter().position(|byte| *byte == b'\n')?;
            Some(self.buffer.drain(..=end).collect())
        }

        /// The next frame, or `None` when `deadline` passes first.
        fn frame(
            &mut self,
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<Option<(u32, u8, Vec<u8>)>, ProviderError> {
            loop {
                if let Some(frame) = self.buffered_frame()? {
                    return Ok(Some(frame));
                }
                if !self.fill(deadline, cancel)? || Instant::now() >= deadline {
                    return self.buffered_frame();
                }
            }
        }

        /// The next frame already read, if whole.
        fn buffered_frame(&mut self) -> Result<Option<(u32, u8, Vec<u8>)>, ProviderError> {
            let Some((channel, kind, length)) = header(&self.buffer) else {
                return Ok(None);
            };
            if length > MAX_MESSAGE {
                return Err(ProviderError::Unavailable("bad-reply"));
            }
            if self.buffer.len() < HEADER + length {
                return Ok(None);
            }
            let payload = self
                .buffer
                .get(HEADER..HEADER + length)
                .unwrap_or_default()
                .to_vec();
            self.buffer.drain(..HEADER + length);
            Ok(Some((channel, kind, payload)))
        }
    }

    /// One request on its own plain connection, within `timeout`.
    fn call<T: serde::de::DeserializeOwned>(
        socket: &Path,
        timeout: Duration,
        cancel: &Arc<Cancel>,
        method: &str,
        params: &Value,
    ) -> Result<T, ProviderError> {
        let deadline = Instant::now() + timeout;
        let mut connection = Connection::open(socket, timeout, cancel)?;
        let (_, mut message) = connection.request(method, params);
        message.push(b'\n');
        connection.write(&message, cancel)?;
        let line = connection
            .line(deadline, cancel)?
            .ok_or(ProviderError::Unavailable("timeout"))?;
        result(&line)
    }

    /// The Herdr Core server and one terminal on it.
    pub struct HerdrCore {
        socket: PathBuf,
        terminal: String,
        timeout: Duration,
        /// The address and start time learnt on the first connection: a
        /// name that later names another terminal is not followed, and
        /// another terminal under the same address is not shown.
        pinned: Mutex<Option<(String, u64)>>,
        /// The core first connected to, which keeps its id across
        /// restarts: another core on the same socket is not followed.
        core: Mutex<Option<String>>,
    }

    impl HerdrCore {
        /// `terminal` is an address such as `t7` or a name; empty can only
        /// list.
        pub fn new(
            endpoint: &str,
            terminal: &str,
            timeout: Duration,
        ) -> Result<Self, ProviderError> {
            if terminal.contains('/') {
                // `machine/t7`: the session would follow `t7` here.
                return Err(ProviderError::Config(
                    "terminals on other machines are not supported".to_owned(),
                ));
            }
            Ok(Self {
                socket: resolve_socket(endpoint)?,
                terminal: terminal.to_owned(),
                timeout,
                pinned: Mutex::new(None),
                core: Mutex::new(None),
            })
        }
    }

    impl Provider for HerdrCore {
        fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
            if self.terminal.is_empty() {
                return Err(ProviderError::Config("no terminal-id selected".to_owned()));
            }
            let pinned = self
                .pinned
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let lookup = pinned
                .as_ref()
                .map_or(self.terminal.as_str(), |(address, _)| address.as_str());
            let facts: Terminal = call(
                &self.socket,
                self.timeout,
                cancel,
                "terminal.get",
                &json!({"terminal": lookup}),
            )?;
            let identity = (facts.address.clone(), facts.created_ms);
            match pinned {
                Some(pinned) if pinned != identity => return Err(ProviderError::Gone("replaced")),
                Some(_) => {}
                None => {
                    *self.pinned.lock().unwrap_or_else(PoisonError::into_inner) = Some(identity);
                }
            }
            match facts.state.as_str() {
                "live" => {}
                "finished" => return Err(ProviderError::Gone(ended(facts.reason.as_deref()))),
                _ => return Err(ProviderError::Unavailable("not-live")),
            }
            let mut session = CoreSession {
                socket: self.socket.clone(),
                address: facts.address.clone(),
                created: facts.created_ms,
                timeout: self.timeout,
                attach: Connection::open(&self.socket, self.timeout, cancel)?,
                events: Connection::open(&self.socket, self.timeout, cancel)?,
                after: 0,
                records: Records::new(),
                ready: Vec::new(),
                resubscribed: None,
                pending: None,
                reread: false,
                retried: false,
            };
            session.ready = session.subscribe(cancel)?;
            let core = session.hello(cancel)?;
            {
                let mut known = self.core.lock().unwrap_or_else(PoisonError::into_inner);
                match known.as_deref() {
                    Some(known) if known != core => return Err(ProviderError::Gone("replaced")),
                    Some(_) => {}
                    None => *known = Some(core),
                }
            }
            Ok(Box::new(session))
        }

        fn list(&self, timeout: Duration) -> Result<Vec<Descriptor>, ProviderError> {
            let cancel = Arc::new(Cancel::default());
            let listed: ListResult =
                call(&self.socket, timeout, &cancel, "terminal.list", &json!({}))?;
            Ok(listed
                .terminals
                .iter()
                .map(|terminal| {
                    let records = terminal_records(terminal);
                    let first = records.get(&None).or_else(|| records.values().next());
                    let (columns, rows) = dimensions(terminal);
                    Descriptor {
                        id: terminal.address.clone(),
                        label: terminal.name.as_deref().and_then(bounded_label),
                        app: first.and_then(|record| record.app.clone()),
                        status: first.map(|record| record.status),
                        columns,
                        rows,
                    }
                })
                .collect())
        }
    }

    struct CoreSession {
        socket: PathBuf,
        address: String,
        /// The terminal's start time, which a terminal under the same
        /// address in another core does not share.
        created: u64,
        timeout: Duration,
        /// The framed connection that reads the screen.
        attach: Connection,
        /// The plain connection that carries the subscription.
        events: Connection,
        /// Events at or below this `seq` are in the last snapshot.
        after: u64,
        /// The record set as last reported.
        records: Records,
        /// Events from subscribing, for the next poll or wait.
        ready: Vec<ProviderEvent>,
        /// When the subscription was last replaced.
        resubscribed: Option<Instant>,
        /// A failure met while changes were still to be reported, for the
        /// next call.
        pending: Option<ProviderError>,
        /// The subscription was replaced, or a paint disagreed with the
        /// records: read the screen at once.
        reread: bool,
        /// The last read was dropped for disagreeing with the records.
        retried: bool,
    }

    impl CoreSession {
        /// Report `events` now and `error` on the next call, so no change
        /// of the record set is lost with the connection.
        fn fail(
            &mut self,
            events: Vec<ProviderEvent>,
            error: ProviderError,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            if events.is_empty() || error == ProviderError::Cancelled {
                return Err(error);
            }
            self.pending = Some(error);
            Ok(events)
        }

        fn is_same(&self, facts: &Terminal) -> bool {
            facts.address == self.address && facts.created_ms == self.created
        }

        /// Switch the attach connection to frames: the core's id.
        fn hello(&mut self, cancel: &Arc<Cancel>) -> Result<String, ProviderError> {
            let deadline = Instant::now() + self.timeout;
            let hello = json!({"jsonrpc": "2.0", "id": 0, "method": "hello",
                "params": {"framed": true, "generation": GENERATION}});
            let mut message = hello.to_string().into_bytes();
            message.push(b'\n');
            self.attach.write(&message, cancel)?;
            let line = self
                .attach
                .line(deadline, cancel)?
                .ok_or(ProviderError::Unavailable("timeout"))?;
            let reply: Value = result(&line)?;
            if reply.get("framed").and_then(Value::as_bool) != Some(true) {
                return Err(ProviderError::Config(
                    "Herdr Core did not switch to frames".to_owned(),
                ));
            }
            Ok(reply
                .pointer("/core/id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned())
        }

        /// Report how the record set changed: records that now ask for a
        /// credential first, then other requests for input, then other
        /// additions and changes, removals last, so a listener between two
        /// of them never sees fewer such requests, or fewer records, than
        /// either set has.
        fn set_records(&mut self, fresh: Records) -> Vec<ProviderEvent> {
            let mut changed: Vec<_> = fresh
                .iter()
                .filter(|(id, record)| self.records.get(*id) != Some(*record))
                .collect();
            changed.sort_by_key(|(_, record)| match (record.status, record.kind) {
                (Status::Blocked, Some(Kind::Auth)) => 0,
                (Status::Blocked, _) => 1,
                _ => 2,
            });
            let mut events: Vec<ProviderEvent> = changed
                .into_iter()
                .map(|(id, record)| ProviderEvent::Status {
                    id: id.clone(),
                    record: Some(record.clone()),
                })
                .collect();
            events.extend(
                self.records
                    .keys()
                    .filter(|id| !fresh.contains_key(*id))
                    .map(|id| ProviderEvent::Status {
                        id: id.clone(),
                        record: None,
                    }),
            );
            self.records = fresh;
            events
        }

        /// Subscribe to the terminal's events on the plain connection and
        /// report the record set of its snapshot.
        fn subscribe(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
            let deadline = Instant::now() + self.timeout;
            let (_, mut message) = self
                .events
                .request("events.subscribe", &json!({"terminal": self.address}));
            message.push(b'\n');
            self.events.write(&message, cancel)?;
            let line = self
                .events
                .line(deadline, cancel)?
                .ok_or(ProviderError::Unavailable("timeout"))?;
            let snapshot: SubscribeResult = result(&line)?;
            self.after = snapshot.seq;
            let Some(facts) = snapshot
                .terminals
                .iter()
                .find(|terminal| terminal.address == self.address)
            else {
                // Gone since it was looked up: connect again to find out.
                return Err(ProviderError::Unavailable("not-found"));
            };
            if !self.is_same(facts) {
                return Err(ProviderError::Gone("replaced"));
            }
            if facts.state == "finished" {
                return Ok(vec![ProviderEvent::Removed(ended(facts.reason.as_deref()))]);
            }
            let fresh = terminal_records(facts);
            Ok(self.set_records(fresh))
        }

        /// Replace a subscription that closed or missed events, unless it
        /// keeps closing.
        fn resubscribe(&mut self, cancel: &Arc<Cancel>) -> Result<(), ProviderError> {
            if self
                .resubscribed
                .is_some_and(|at| at.elapsed() < RESUBSCRIBE_AFTER)
            {
                return Err(ProviderError::Unavailable("events-closed"));
            }
            self.events = Connection::open(&self.socket, self.timeout, cancel)?;
            self.resubscribed = Some(Instant::now());
            let events = self.subscribe(cancel)?;
            self.ready.extend(events);
            self.reread = true;
            Ok(())
        }

        /// Resubscribe, adding the snapshot's changes to `events`.
        fn renew(
            &mut self,
            events: &mut Vec<ProviderEvent>,
            cancel: &Arc<Cancel>,
        ) -> Result<(), ProviderError> {
            self.resubscribe(cancel)?;
            events.append(&mut self.ready);
            Ok(())
        }

        /// Apply the notification lines read so far, waiting until
        /// `deadline` for the first change.
        fn take_events(
            &mut self,
            deadline: Instant,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            if let Some(error) = self.pending.take() {
                return Err(error);
            }
            let mut events = std::mem::take(&mut self.ready);
            // Past the deadline, or with a change to report, one more read
            // at most: a steady stream of notifications does not hold the
            // changes back.
            let mut read_late = false;
            loop {
                if matches!(events.last(), Some(ProviderEvent::Removed(_))) {
                    return Ok(events);
                }
                let late = !events.is_empty() || Instant::now() >= deadline;
                let line = if late && read_late {
                    Ok(self.events.buffered_line())
                } else {
                    read_late |= late;
                    self.events
                        .line(if late { Instant::now() } else { deadline }, cancel)
                };
                let line = match line {
                    Ok(Some(line)) => line,
                    Ok(None) => return Ok(events),
                    Err(ProviderError::Unavailable(_)) => {
                        // Events may have been missed.
                        if let Err(error) = self.renew(&mut events, cancel) {
                            return self.fail(events, error);
                        }
                        continue;
                    }
                    Err(error) => return self.fail(events, error),
                };
                let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                    continue;
                };
                if message.get("error").is_some() {
                    // The core ended the subscription.
                    if let Err(error) = self.renew(&mut events, cancel) {
                        return self.fail(events, error);
                    }
                    continue;
                }
                let Some((seq, change)) = change(&message, &self.address) else {
                    continue;
                };
                if seq != 0 && seq <= self.after {
                    continue;
                }
                self.after = self.after.max(seq);
                match change {
                    Change::Records(fresh) => events.extend(self.set_records(fresh)),
                    Change::Removed(reason) => events.push(ProviderEvent::Removed(reason)),
                    Change::Lost(reason) => {
                        return self.fail(events, ProviderError::Unavailable(reason));
                    }
                    Change::Gap => {
                        if let Err(error) = self.renew(&mut events, cancel) {
                            return self.fail(events, error);
                        }
                    }
                }
            }
        }

        /// One observing attach: the terminal's facts and its first paint.
        fn read_screen(
            &mut self,
            cancel: &Arc<Cancel>,
        ) -> Result<(Terminal, Vec<u8>), ProviderError> {
            let deadline = Instant::now() + self.timeout;
            let (id, request) = self.attach.request(
                "terminal.attach",
                &json!({"terminal": self.address, "cols": 80, "rows": 24, "observe": true}),
            );
            self.attach.write(&frame(0, DATA, &request), cancel)?;
            // Output of a channel may come before the reply that names it.
            let mut early: HashMap<u32, Vec<u8>> = HashMap::new();
            let mut closed: Vec<u32> = Vec::new();
            let mut early_bytes = 0_usize;
            let attached = loop {
                if Instant::now() >= deadline {
                    return Err(ProviderError::Unavailable("timeout"));
                }
                let (channel, kind, payload) = self
                    .attach
                    .frame(deadline, cancel)?
                    .ok_or(ProviderError::Unavailable("timeout"))?;
                if channel != 0 {
                    if kind == DATA {
                        early_bytes += payload.len();
                        if early_bytes > MAX_PAINT {
                            return Err(ProviderError::Unavailable("too-large"));
                        }
                        let credit = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                        self.attach
                            .write(&frame(channel, CREDIT, &credit.to_le_bytes()), cancel)?;
                        early.entry(channel).or_default().extend(payload);
                    } else if kind == CLOSE {
                        closed.push(channel);
                    }
                    continue;
                }
                let reply: Value = serde_json::from_slice(&payload)
                    .map_err(|_invalid| ProviderError::Unavailable("bad-reply"))?;
                if reply.get("id").and_then(Value::as_u64) == Some(id) {
                    break result::<AttachResult>(&payload)?;
                }
            };
            let channel = attached.channel;
            let mut paint = early.remove(&channel).unwrap_or_default();
            if closed.contains(&channel) && paint_end(&paint).is_none() {
                return Err(ProviderError::Unavailable("closed"));
            }
            let mut quiet_since = Instant::now();
            let end = loop {
                if paint.len() > MAX_PAINT {
                    return Err(ProviderError::Unavailable("too-large"));
                }
                if let Some(end) = paint_end(&paint) {
                    break end;
                }
                if Instant::now() >= deadline {
                    return Err(ProviderError::Unavailable("timeout"));
                }
                // Without the usual trailer, a paint ends with a quiet gap
                // between whole frames, never at the request's deadline.
                let until = if paint.is_empty() || !self.attach.buffer.is_empty() {
                    deadline
                } else {
                    (quiet_since + QUIET).min(deadline)
                };
                match self.attach.frame(until, cancel)? {
                    Some((from, DATA, payload)) if from == channel => {
                        let credit = u32::try_from(payload.len()).unwrap_or(u32::MAX);
                        self.attach
                            .write(&frame(channel, CREDIT, &credit.to_le_bytes()), cancel)?;
                        paint.extend(payload);
                        quiet_since = Instant::now();
                    }
                    Some((from, CLOSE, _)) if from == channel => {
                        return Err(ProviderError::Unavailable("closed"));
                    }
                    // Late output of a closed channel, or credit.
                    Some(_) => {}
                    // A frame began arriving: wait for the rest.
                    None if !self.attach.buffer.is_empty() => {}
                    None if Instant::now() >= deadline => {
                        return Err(ProviderError::Unavailable("timeout"));
                    }
                    None => break paint.len(),
                }
            };
            paint.truncate(end);
            self.attach.write(&frame(channel, CLOSE, &[]), cancel)?;
            Ok((attached.terminal, paint))
        }
    }

    impl Session for CoreSession {
        fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
            let mut events = self.take_events(Instant::now(), cancel)?;
            // Nothing is read once the connection is known to be lost.
            if self.pending.is_some() || matches!(events.last(), Some(ProviderEvent::Removed(_))) {
                return Ok(events);
            }
            // A subscription replaced from here on asks for another read.
            self.reread = false;
            let before = self.records.clone();
            let read = self.read_screen(cancel);
            // An ended terminal explains a failed read.
            let later = match self.take_events(Instant::now(), cancel) {
                Ok(later) => later,
                Err(error) => return self.fail(events, error),
            };
            if self.pending.is_some() || matches!(later.last(), Some(ProviderEvent::Removed(_))) {
                events.extend(later);
                return Ok(events);
            }
            // Where the changes that came during the read begin.
            let first = events.len();
            events.extend(later);
            let (facts, paint) = match read {
                Ok(read) => read,
                Err(ProviderError::Gone(_)) => {
                    // Finished or removed since the last read: say which.
                    let facts = call::<Terminal>(
                        &self.socket,
                        self.timeout,
                        cancel,
                        "terminal.get",
                        &json!({"terminal": self.address}),
                    );
                    let reason = match facts {
                        Ok(facts) if !self.is_same(&facts) => "replaced",
                        Ok(facts) if facts.state == "finished" => ended(facts.reason.as_deref()),
                        Ok(_) => {
                            return self.fail(events, ProviderError::Unavailable("not-live"));
                        }
                        Err(ProviderError::Gone(_)) => "closed",
                        Err(error) => return self.fail(events, error),
                    };
                    events.push(ProviderEvent::Removed(reason));
                    return Ok(events);
                }
                Err(error) => return self.fail(events, error),
            };
            if !self.is_same(&facts) {
                return self.fail(events, ProviderError::Gone("replaced"));
            }
            if facts.state == "finished" {
                events.push(ProviderEvent::Removed(ended(facts.reason.as_deref())));
                return Ok(events);
            }
            // The attach reports the records the paint was taken with. The
            // screen goes before the changes that came during the read
            // when it may predate them, and after them only when it shows
            // them; one that matches neither set is dropped and read again
            // once at once, then at the next scheduled read.
            let painted = terminal_records(&facts);
            let (columns, rows) = dimensions(&facts);
            let screen = ProviderEvent::Screen(screen(&paint, columns, rows));
            if painted == before {
                events.insert(first, screen);
            } else if painted == self.records {
                events.push(screen);
            } else {
                self.reread = !self.retried;
                self.retried = true;
                return Ok(events);
            }
            self.retried = false;
            Ok(events)
        }

        fn wait(
            &mut self,
            deadline: Instant,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            // Return with the first change, so it reaches the element at
            // once rather than at the next read.
            while !cancel.is_cancelled() && Instant::now() < deadline {
                let slice = if self.reread {
                    Instant::now()
                } else {
                    (Instant::now() + SLICE).min(deadline)
                };
                let mut events = self.take_events(slice, cancel)?;
                if self.reread {
                    // A new subscription: its records come with a fresh
                    // screen, as after a loss.
                    match self.poll(cancel) {
                        Ok(more) => events.extend(more),
                        Err(error) => return self.fail(events, error),
                    }
                    return Ok(events);
                }
                if !events.is_empty() {
                    return Ok(events);
                }
            }
            if cancel.is_cancelled() {
                return Err(ProviderError::Cancelled);
            }
            Ok(Vec::new())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::io::{Read as _, Write as _};
        use std::os::unix::net::UnixStream;
        use std::sync::Arc;
        use std::thread;
        use std::time::{Duration, Instant};

        use serde_json::{Value, json};

        use super::{CLOSE, CREDIT, CoreSession, DATA, HEADER, header};
        use crate::provider::{Cancel, ProviderError, ProviderEvent, Records};

        const PAINT: &[u8] = b"\x1b[Habcd\x1b[1;5H\x1b[0m\x1b[?9001l";

        /// A session whose attach connection is `CoreSession`'s end of a
        /// pair: the test plays the core on the other end.
        fn session(cancel: &Arc<Cancel>) -> (CoreSession, UnixStream, UnixStream) {
            let (attach, core) = UnixStream::pair().expect("pair");
            let (events, feed) = UnixStream::pair().expect("pair");
            let timeout = Duration::from_secs(2);
            let session = CoreSession {
                socket: "/nonexistent".into(),
                address: "t1".to_owned(),
                created: 0,
                timeout,
                attach: super::Connection::wrap(attach, timeout, cancel).expect("attach"),
                events: super::Connection::wrap(events, timeout, cancel).expect("events"),
                after: 0,
                records: Records::new(),
                ready: Vec::new(),
                resubscribed: None,
                pending: None,
                reread: false,
                retried: false,
            };
            (session, core, feed)
        }

        fn read_frame(stream: &mut UnixStream) -> (u32, u8, Vec<u8>) {
            let mut head = [0_u8; HEADER];
            stream.read_exact(&mut head).expect("header");
            let (channel, kind, length) = header(&head).expect("header");
            let mut payload = vec![0_u8; length];
            stream.read_exact(&mut payload).expect("payload");
            (channel, kind, payload)
        }

        fn send(stream: &mut UnixStream, channel: u32, kind: u8, payload: &[u8]) {
            stream
                .write_all(&super::frame(channel, kind, payload))
                .expect("send");
        }

        /// Read the attach request and answer it on `channel`.
        fn reply(core: &mut UnixStream, channel: u32) {
            reply_with(core, channel, |_| {});
        }

        /// Read the attach request; `before` may send frames ahead of the
        /// reply.
        fn reply_with(core: &mut UnixStream, channel: u32, before: impl FnOnce(&mut UnixStream)) {
            let facts = json!({"address": "t1", "created_ms": 0, "cols": 4, "rows": 1,
                "state": "live"});
            reply_facts(core, channel, &facts, before);
        }

        /// Answer the attach with `facts`, after `before`.
        fn reply_facts(
            core: &mut UnixStream,
            channel: u32,
            facts: &Value,
            before: impl FnOnce(&mut UnixStream),
        ) {
            let (_, _, request) = read_frame(core);
            let request: Value = serde_json::from_slice(&request).expect("request");
            assert_eq!(request["params"]["observe"], json!(true));
            before(core);
            let reply = json!({"jsonrpc": "2.0", "id": request["id"], "result": {
                "channel": channel,
                "terminal": facts,
            }});
            send(core, 0, DATA, reply.to_string().as_bytes());
        }

        /// What the core received after the request, until the session
        /// closed its end.
        fn rest(core: &mut UnixStream) -> Vec<(u32, u8, Vec<u8>)> {
            core.set_read_timeout(Some(Duration::from_millis(200)))
                .expect("timeout");
            let mut frames = Vec::new();
            let mut head = [0_u8; HEADER];
            while core.read_exact(&mut head).is_ok() {
                let (channel, kind, length) = header(&head).expect("header");
                let mut payload = vec![0_u8; length];
                core.read_exact(&mut payload).expect("payload");
                frames.push((channel, kind, payload));
            }
            frames
        }

        #[test]
        fn output_before_the_reply_is_credited_and_kept() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            let (first, second) = PAINT.split_at(6);
            let play = thread::spawn(move || {
                reply_with(&mut core, 3, |core| send(core, 3, DATA, first));
                send(&mut core, 3, DATA, second);
                rest(&mut core)
            });
            let (_, paint) = session.read_screen(&cancel).expect("read");
            drop(session);
            assert_eq!(paint, PAINT);
            let frames = play.join().expect("core");
            let credit: u32 = frames
                .iter()
                .filter(|(channel, kind, _)| *channel == 3 && *kind == CREDIT)
                .map(|(_, _, bytes)| u32::from_le_bytes(bytes[..4].try_into().expect("u32")))
                .sum();
            assert_eq!(credit as usize, PAINT.len());
            assert!(
                frames
                    .iter()
                    .any(|(channel, kind, _)| *channel == 3 && *kind == CLOSE)
            );
        }

        #[test]
        fn a_channel_closed_before_the_reply_fails_the_read() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            let play = thread::spawn(move || {
                reply_with(&mut core, 3, |core| {
                    send(core, 3, DATA, &PAINT[..6]);
                    send(core, 3, CLOSE, &[]);
                });
                rest(&mut core)
            });
            let result = session.read_screen(&cancel);
            drop(session);
            assert_eq!(result.err(), Some(ProviderError::Unavailable("closed")));
            play.join().expect("core");
        }

        #[test]
        fn a_frame_split_across_a_pause_is_waited_for() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            // No trailer, so only quiet can end it, and a frame still
            // arriving is not quiet.
            let body = b"\x1b[Habcd";
            let play = thread::spawn(move || {
                reply(&mut core, 1);
                send(&mut core, 1, DATA, b"\x1b[H");
                // Within the quiet gap, the start of a frame whose rest
                // comes well after it.
                thread::sleep(Duration::from_millis(20));
                let frame = super::super::frame(1, DATA, &body[3..]);
                core.write_all(&frame[..5]).expect("send");
                thread::sleep(Duration::from_millis(150));
                core.write_all(&frame[5..]).expect("send");
                rest(&mut core)
            });
            let (_, paint) = session.read_screen(&cancel).expect("read");
            drop(session);
            assert_eq!(paint, body);
            play.join().expect("core");
        }

        #[test]
        fn closing_an_old_channel_is_ignored() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            let play = thread::spawn(move || {
                reply(&mut core, 2);
                send(&mut core, 1, CLOSE, &[]);
                send(&mut core, 2, DATA, PAINT);
                rest(&mut core)
            });
            let (_, paint) = session.read_screen(&cancel).expect("read");
            drop(session);
            assert_eq!(paint, PAINT);
            play.join().expect("core");
        }

        #[test]
        fn closing_the_channel_mid_paint_fails_the_read() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            let play = thread::spawn(move || {
                reply(&mut core, 1);
                send(&mut core, 1, DATA, &PAINT[..6]);
                send(&mut core, 1, CLOSE, &[]);
                rest(&mut core)
            });
            let started = Instant::now();
            let result = session.read_screen(&cancel);
            drop(session);
            assert_eq!(result.err(), Some(ProviderError::Unavailable("closed")));
            assert!(started.elapsed() < Duration::from_secs(1));
            play.join().expect("core");
        }

        #[test]
        fn another_terminal_under_the_same_address_is_not_shown() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, _feed) = session(&cancel);
            session.created = 1_000;
            let play = thread::spawn(move || {
                reply(&mut core, 1);
                send(&mut core, 1, DATA, PAINT);
                rest(&mut core)
            });
            let result = crate::provider::Session::poll(&mut session, &cancel);
            drop(session);
            assert_eq!(result.err(), Some(ProviderError::Gone("replaced")));
            play.join().expect("core");
        }

        /// A poll during which the root record goes through `changes`
        /// (`None` clears it), of a paint taken with `painted`: the kinds
        /// of event, in order, and whether it asks to read again.
        fn poll_with_changes(
            painted: Option<&str>,
            changes: &'static [Option<&'static str>],
            retried: bool,
        ) -> (Vec<&'static str>, bool) {
            let cancel = Arc::new(Cancel::default());
            let (mut session, mut core, mut feed) = session(&cancel);
            session.retried = retried;
            let mut facts = json!({"address": "t1", "created_ms": 0, "cols": 4, "rows": 1,
                "state": "live"});
            if let Some(state) = painted {
                facts["status"] = json!({"state": state});
            }
            let play = thread::spawn(move || {
                reply_facts(&mut core, 1, &facts, |_| {
                    for (seq, state) in (1_u64..).zip(changes) {
                        let status = state.map(|state| json!({"state": state}));
                        let event = json!({"jsonrpc": "2.0", "method": "event", "params": {
                            "type": "status", "terminal": "t1", "seq": seq,
                            "data": {"status": status, "records": null},
                        }});
                        feed.write_all(format!("{event}\n").as_bytes())
                            .expect("send");
                    }
                    thread::sleep(Duration::from_millis(20));
                });
                send(&mut core, 1, DATA, PAINT);
                rest(&mut core);
                feed
            });
            let events = crate::provider::Session::poll(&mut session, &cancel).expect("poll");
            let reread = session.reread;
            drop(session);
            play.join().expect("core");
            let kinds = events
                .iter()
                .map(|event| match event {
                    ProviderEvent::Screen(_) => "screen",
                    ProviderEvent::Status { .. } => "status",
                    ProviderEvent::Removed(_) => "removed",
                })
                .collect();
            (kinds, reread)
        }

        #[test]
        fn a_screen_follows_the_changes_it_shows() {
            assert_eq!(
                poll_with_changes(Some("blocked"), &[Some("blocked")], false),
                (vec!["status", "screen"], false)
            );
        }

        #[test]
        fn a_screen_precedes_the_changes_it_does_not_show() {
            assert_eq!(
                poll_with_changes(None, &[Some("blocked")], false),
                (vec!["screen", "status"], false)
            );
        }

        #[test]
        fn a_screen_that_may_predate_undone_changes_precedes_them() {
            assert_eq!(
                poll_with_changes(None, &[Some("blocked"), None], false),
                (vec!["screen", "status", "status"], false)
            );
        }

        #[test]
        fn a_screen_matching_neither_set_is_read_again_once() {
            assert_eq!(
                poll_with_changes(Some("done"), &[Some("blocked")], false),
                (vec!["status"], true)
            );
            assert_eq!(
                poll_with_changes(Some("done"), &[Some("blocked")], true),
                (vec!["status"], false)
            );
        }

        #[test]
        fn a_request_for_input_is_reported_before_other_changes() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, _core, _feed) = session(&cancel);
            let record = |state: &str, kind: &str| {
                super::super::record(
                    &serde_json::from_value(json!({"state": state, "kind": kind})).expect("record"),
                )
            };
            session.records = Records::from([
                (Some("a".to_owned()), record("blocked", "auth")),
                (Some("b".to_owned()), record("working", "auth")),
            ]);
            let events = session.set_records(Records::from([
                (Some("a".to_owned()), record("blocked", "question")),
                (Some("b".to_owned()), record("blocked", "auth")),
            ]));
            let first = match &events[0] {
                ProviderEvent::Status { id, .. } => id.clone(),
                other => panic!("{other:?}"),
            };
            assert_eq!(first.as_deref(), Some("b"));
        }

        #[test]
        fn a_terminal_on_another_machine_is_refused() {
            let refused = super::HerdrCore::new("/run/hc.sock", "host/t3", Duration::from_secs(1));
            assert!(matches!(refused, Err(ProviderError::Config(_))));
        }

        #[test]
        fn events_already_sent_are_read_without_waiting() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, _core, mut feed) = session(&cancel);
            let event = json!({"jsonrpc": "2.0", "method": "event", "params": {
                "type": "status", "terminal": "t1", "seq": 4,
                "data": {"status": null, "records": {"a": {"state": "working"}}},
            }});
            feed.write_all(format!("{event}\n").as_bytes())
                .expect("send");
            thread::sleep(Duration::from_millis(20));
            let events = session
                .take_events(Instant::now(), &cancel)
                .expect("events");
            assert_eq!(events.len(), 1, "{events:?}");
        }

        #[test]
        fn a_steady_stream_of_events_does_not_hold_changes_back() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, _core, mut feed) = session(&cancel);
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let feeding = Arc::clone(&stop);
            let play = thread::spawn(move || {
                let mut seq = 0_u64;
                while !feeding.load(std::sync::atomic::Ordering::Relaxed) {
                    seq += 1;
                    let state = if seq.is_multiple_of(2) {
                        "working"
                    } else {
                        "idle"
                    };
                    let event = json!({"jsonrpc": "2.0", "method": "event", "params": {
                        "type": "status", "terminal": "t1", "seq": seq,
                        "data": {"status": null, "records": {"a": {"state": state}}},
                    }});
                    if feed.write_all(format!("{event}\n").as_bytes()).is_err() {
                        return;
                    }
                }
            });
            thread::sleep(Duration::from_millis(20));
            let started = Instant::now();
            let events = session
                .take_events(Instant::now(), &cancel)
                .expect("events");
            let took = started.elapsed();
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            drop(session);
            play.join().expect("feed");
            assert_ne!(events, Vec::new());
            assert!(took < Duration::from_millis(200), "{took:?}");
        }

        #[test]
        fn changes_before_a_loss_are_reported_first() {
            let cancel = Arc::new(Cancel::default());
            let (mut session, _core, mut feed) = session(&cancel);
            let status = json!({"jsonrpc": "2.0", "method": "event", "params": {
                "type": "status", "terminal": "t1", "seq": 4,
                "data": {"status": null, "records": {"a": {"state": "working"}}},
            }});
            let stopped = json!({"jsonrpc": "2.0", "method": "event", "params": {
                "type": "finished", "terminal": "t1", "seq": 5,
                "data": {"reason": "server_stop"},
            }});
            feed.write_all(format!("{status}\n{stopped}\n").as_bytes())
                .expect("send");
            thread::sleep(Duration::from_millis(20));
            let events = session
                .take_events(Instant::now(), &cancel)
                .expect("events");
            assert_eq!(events.len(), 1, "{events:?}");
            assert_eq!(
                session.take_events(Instant::now(), &cancel).err(),
                Some(ProviderError::Unavailable("stopped"))
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/herdr-core");

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIXTURES}/{name}")).expect("fixture")
    }

    fn paint(name: &str) -> Vec<u8> {
        let value: Value = serde_json::from_slice(&fixture(name)).expect("json");
        value["data"].as_str().expect("data").as_bytes().to_vec()
    }

    fn events() -> Vec<Value> {
        String::from_utf8(fixture("events.jsonl"))
            .expect("text")
            .lines()
            .map(|line| serde_json::from_str(line).expect("event"))
            .collect()
    }

    #[test]
    fn a_first_paint_decodes_like_a_herdr_read() {
        let facts: AttachResult = result(&fixture("attach-reply.json")).expect("attach");
        let (columns, rows) = dimensions(&facts.terminal);
        let before = screen(&paint("paint-before-erase.json"), columns, rows);
        assert!(
            before
                .row_text(0)
                .starts_with("bold red indexed 45 rgb orange")
        );
        assert!(before.row_text(1).contains("Čačak Đurđevdan šž"));
        assert!(before.row_text(1).contains("Ћирилица Љубав Џеп"));
        assert_eq!(before.row_text(2), "wide: 中文 ok");
        assert_eq!(before.row_text(3), "TO BE ERASED");
        let red = before.cell(0, 0).expect("cell").style;
        assert_eq!(red.fg, crate::screen::Color::Indexed(1));
        let after = screen(&paint("paint-after-erase.json"), columns, rows);
        assert_eq!(after.row_text(3), "", "the erased row is blank");
        assert_eq!(after.row_text(4), "counter:    19");
        assert_eq!(after.row_text(5), "done, idle");
    }

    #[test]
    fn a_full_screen_program_keeps_leading_blank_rows() {
        let screen = screen(&paint("paint-fullscreen.json"), 80, 24);
        assert_eq!(screen.row_text(0), "");
        assert_eq!(screen.row_text(21), "#!/bin/sh");
        assert_eq!(screen.row_text(23), "pager-demo.sh (END)");
    }

    #[test]
    fn a_paint_ends_after_its_trailer_and_status() {
        for name in [
            "paint-before-erase.json",
            "paint-after-erase.json",
            "paint-fullscreen.json",
        ] {
            let paint = paint(name);
            assert_eq!(paint_end(&paint), Some(paint.len()), "{name}");
            let mut longer = paint.clone();
            longer.extend_from_slice(b"\r\nlive output");
            assert_eq!(paint_end(&longer), Some(paint.len()), "{name}");
            let cut = paint.len() - 3;
            assert_ne!(
                paint_end(paint.get(..cut).expect("cut")),
                Some(cut),
                "{name}"
            );
        }
        let trailer = b"x\x1b[3;12H\x1b[0m\x1b[?9001l";
        let with = |more: &[u8]| [trailer.as_slice(), more].concat();
        assert_eq!(paint_end(&with(b"\x1b]75")), None, "maybe a record");
        assert_eq!(paint_end(&with(b"\x1b]7501;state=idle")), None);
        assert_eq!(
            paint_end(&with(b"\x1b]7501;state=idle\x07z")),
            Some(trailer.len() + 18)
        );
        assert_eq!(paint_end(&with(b"z")), Some(trailer.len()));
        assert_eq!(paint_end(b"no trailer"), None);
        // The mode reset alone, as among the resets at the top, is not
        // the end.
        assert_eq!(paint_end(b"\x1b[?9001l\x1b[0m\x1b[?9001lrows"), None);
    }

    #[test]
    fn frames_round_trip() {
        let bytes = frame(7, CREDIT, &512_u32.to_le_bytes());
        assert_eq!(header(&bytes), Some((7, CREDIT, 4)));
        assert_eq!(bytes.get(HEADER..), Some(&512_u32.to_le_bytes()[..]));
        assert_eq!(header(bytes.get(..HEADER - 1).expect("short")), None);
    }

    #[test]
    fn records_keep_no_text_and_bound_progress() {
        let reported: HcRecord = serde_json::from_value(json!({
            "state": "blocked", "kind": "auth", "app": "build", "progress": 250,
            "title": "a title", "msg": "a secret"
        }))
        .expect("record");
        let kept = record(&reported);
        assert_eq!(kept.status, Status::Blocked);
        assert_eq!(kept.kind, Some(Kind::Auth));
        assert_eq!(kept.progress, Some(100));
        assert!(!format!("{kept:?}").contains("secret"));
        let unknown: HcRecord = serde_json::from_value(json!({"state": "thinking"})).expect("x");
        assert_eq!(record(&unknown).status, Status::Idle);
    }

    #[test]
    fn events_change_only_their_terminal() {
        let changes: Vec<(u64, Change)> = events()
            .iter()
            .filter_map(|event| change(event, "t1"))
            .collect();
        let sets: Vec<Vec<(Option<String>, Status)>> = changes
            .iter()
            .filter_map(|(_, change)| match change {
                Change::Records(set) => Some(
                    set.iter()
                        .map(|(id, record)| (id.clone(), record.status))
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        let build = || Some("build".to_owned());
        let test = || Some("build/test".to_owned());
        assert_eq!(
            sets,
            [
                vec![(None, Status::Working)],
                vec![(None, Status::Working), (build(), Status::Working)],
                vec![
                    (None, Status::Working),
                    (build(), Status::Working),
                    (test(), Status::Blocked)
                ],
                vec![(None, Status::Working)],
                vec![(None, Status::Done)],
                vec![],
            ]
        );
        assert_eq!(
            changes.last().map(|(_, change)| change),
            Some(&Change::Removed("closed"))
        );
        assert!(changes.contains(&(11, Change::Removed("exited"))));
        assert!(
            events().iter().all(|event| change(event, "t2").is_none()),
            "another terminal's events are ignored"
        );
        let missed = json!({"jsonrpc": "2.0", "method": "missed", "params": {}});
        assert_eq!(change(&missed, "t1"), Some((0, Change::Gap)));
    }

    #[test]
    fn a_terminal_ended_by_a_stop_is_lost_not_gone() {
        let finished = |reason: &str| {
            json!({"jsonrpc": "2.0", "method": "event", "params": {
                "terminal": "t1", "seq": 3, "type": "finished", "data": {"reason": reason}}})
        };
        assert_eq!(
            change(&finished("killed"), "t1"),
            Some((3, Change::Removed("closed")))
        );
        assert_eq!(
            change(&finished("server_stop"), "t1"),
            Some((3, Change::Lost("stopped")))
        );
    }

    #[test]
    fn failures_map_to_provider_errors() {
        let error = result::<Terminal>(&fixture("not-found.json")).expect_err("error");
        assert_eq!(error, ProviderError::Gone("not-found"));
        assert!(matches!(failure("needs_framed"), ProviderError::Config(_)));
        assert_eq!(failure("busy"), ProviderError::Unavailable("error-reply"));
    }

    #[test]
    fn facts_give_size_and_records() {
        let facts: Terminal = result(&fixture("terminal-get.json")).expect("facts");
        assert_eq!(facts.address, "t1");
        assert_eq!(dimensions(&facts), (200, 120));
        let records = terminal_records(&facts);
        assert_eq!(
            records.get(&None).map(|record| record.status),
            Some(Status::Working)
        );
        let finished: Terminal = result(&fixture("terminal-get-finished.json")).expect("facts");
        assert_eq!(finished.state, "finished");
        assert!(terminal_records(&finished).is_empty());
        let listed: ListResult = result(&fixture("terminal-list.json")).expect("list");
        assert_eq!(listed.terminals.len(), 1);
    }
}
