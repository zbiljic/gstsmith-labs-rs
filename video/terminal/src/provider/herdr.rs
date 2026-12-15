//! The Herdr TUI socket API.
//!
//! `pane.read` with `source: visible` and `format: ansi` returns one
//! complete formatted viewport. Each read becomes a fresh grid; nothing is
//! carried from one read to the next. Every request opens its own
//! connection, which Herdr closes after one reply. Events arrive on one
//! held subscription. Only read-only methods are used.
//!
//! Herdr ends a subscription that falls behind its retained event
//! history, so the session asks only for small, rare events: the
//! session-wide `layout.updated` (a whole workspace layout each time) is
//! not subscribed; the pane's layout is read again at most once a second.
//! A closed subscription is an event gap, not a lost terminal: the session
//! subscribes again and reads the pane at once.

use serde::Deserialize;

use super::{ProgramRecord, ProviderError, Records, Status, bounded_label};
use crate::screen::Screen;

#[cfg(unix)]
pub use client::{Herdr, resolve_socket};

#[derive(Debug, Deserialize)]
pub struct Reply<T> {
    pub result: Option<T>,
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorBody {
    pub code: String,
}

#[derive(Debug, Deserialize)]
pub struct ReadResult {
    pub read: Read,
}

#[derive(Debug, Deserialize)]
pub struct Read {
    pub text: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Deserialize)]
pub struct PaneResult {
    pub pane: Pane,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Pane {
    pub pane_id: String,
    pub terminal_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub agent_status: Option<String>,
    #[serde(default)]
    pub scroll: Option<Scroll>,
}

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Scroll {
    pub viewport_rows: u64,
}

#[derive(Debug, Deserialize)]
pub struct LayoutResult {
    pub layout: Layout,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Layout {
    pub panes: Vec<LayoutPane>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LayoutPane {
    pub pane_id: String,
    pub rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Rect {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Deserialize)]
pub struct SnapshotResult {
    pub snapshot: Snapshot,
}

#[derive(Debug, Deserialize)]
pub struct Snapshot {
    pub panes: Vec<Pane>,
    #[serde(default)]
    pub layouts: Vec<Layout>,
}

/// Decode a reply line into its result, mapping Herdr's error codes.
pub fn result<T: serde::de::DeserializeOwned>(line: &[u8]) -> Result<T, ProviderError> {
    let reply: Reply<T> =
        serde_json::from_slice(line).map_err(|_invalid| ProviderError::Unavailable("bad-reply"))?;
    if let Some(error) = reply.error {
        return Err(match error.code.as_str() {
            "pane_not_found" | "not_found" => ProviderError::Gone("not-found"),
            "invalid_request" | "invalid_params" => {
                ProviderError::Config("Herdr rejected the request".to_owned())
            }
            _ => ProviderError::Unavailable("error-reply"),
        });
    }
    reply.result.ok_or(ProviderError::Unavailable("bad-reply"))
}

/// The terminal's size in cells. Herdr reports the rows; the columns are
/// estimated from the pane rectangle less the border the rows show,
/// which can leave one blank column too many. The rectangle follows the
/// attached client and can be stale, so the session also widens the grid
/// to the widest row it has read.
#[must_use]
pub fn dimensions(pane: &Pane, rect: Option<Rect>) -> (u16, u16) {
    let rows = pane
        .scroll
        .and_then(|scroll| u16::try_from(scroll.viewport_rows).ok())
        .or(rect.map(|rect| rect.height))
        .unwrap_or(24)
        .max(1);
    let columns = rect.map_or(80, |rect| {
        let border = rect.height.saturating_sub(rows);
        rect.width.saturating_sub(border).max(1)
    });
    (columns, rows)
}

/// The rectangle of a pane in a layout.
#[must_use]
pub fn rect_of(layout: &Layout, pane_id: &str) -> Option<Rect> {
    layout
        .panes
        .iter()
        .find(|pane| pane.pane_id == pane_id)
        .map(|pane| pane.rect)
}

/// Decode a visible ANSI read into a grid of the pane's size.
#[must_use]
pub fn screen(read: &Read, columns: u16, rows: u16) -> Screen {
    Screen::decode(&read.text, columns, rows)
}

/// Herdr keeps one agent state per pane: the default record. `unknown`
/// means no report.
#[must_use]
pub fn records(agent: Option<&str>, status: Option<&str>) -> Records {
    let mut records = Records::new();
    if let Some(status) = status.and_then(Status::parse) {
        records.insert(
            None,
            ProgramRecord {
                status,
                app: agent.and_then(bounded_label),
                progress: None,
                kind: None,
            },
        );
    }
    records
}

#[cfg(unix)]
mod client {
    use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use serde_json::json;
    use socket2::{Domain, SockAddr, Socket, Type};

    use super::{
        LayoutResult, Pane, PaneResult, ReadResult, Rect, SnapshotResult, dimensions, records,
        rect_of, result, screen,
    };
    use crate::provider::{
        Cancel, Descriptor, OpenGuard, Provider, ProviderError, ProviderEvent, Session, Status,
        bounded_label,
    };
    use crate::screen::{MAX_COLUMNS, Screen};

    /// The longest reply line accepted.
    const MAX_LINE: usize = 8 * 1024 * 1024;

    /// How long one wait on the subscription may block before checking
    /// the deadline.
    const SLICE: Duration = Duration::from_millis(100);

    /// A subscription that closes again sooner than this after the last
    /// resubscription counts as a lost connection.
    const RESUBSCRIBE_AFTER: Duration = Duration::from_secs(1);

    /// How often the pane's rectangle is read again, besides on a change
    /// of rows.
    const LAYOUT_EVERY: Duration = Duration::from_secs(1);

    static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
        gst::DebugCategory::new(
            "terminalsrc-herdr",
            gst::DebugColorFlags::empty(),
            Some("Herdr connections of terminalsrc"),
        )
    });

    /// Providers made in this process so far.
    static PROVIDERS: AtomicU64 = AtomicU64::new(0);

    /// Request IDs that tell connections apart in Herdr's log:
    /// `terminalsrc-<pid>-<provider>:<method>:<connection>`. No pane IDs
    /// or titles.
    struct Ids {
        prefix: String,
        next: AtomicU64,
    }

    impl Ids {
        fn new() -> Self {
            let serial = PROVIDERS.fetch_add(1, Ordering::Relaxed) + 1;
            Self {
                prefix: format!("terminalsrc-{}-{serial}", std::process::id()),
                next: AtomicU64::new(1),
            }
        }

        fn next(&self, method: &str) -> String {
            let serial = self.next.fetch_add(1, Ordering::Relaxed);
            format!("{}:{method}:{serial}", self.prefix)
        }
    }

    /// The socket of an endpoint: empty or `default` is the session this
    /// process runs in (`HERDR_SOCKET_PATH`) or the per-user default; an
    /// absolute path names a socket directly.
    pub fn resolve_socket(endpoint: &str) -> Result<PathBuf, ProviderError> {
        if endpoint.is_empty() || endpoint == "default" {
            if let Some(path) = std::env::var_os("HERDR_SOCKET_PATH").filter(|p| !p.is_empty()) {
                return Ok(PathBuf::from(path));
            }
            let home = std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .ok_or_else(|| {
                    ProviderError::Config("no HOME to find the Herdr socket in".to_owned())
                })?;
            return Ok(Path::new(&home).join(".config/herdr/herdr.sock"));
        }
        let path = Path::new(endpoint);
        if path.is_absolute() {
            Ok(path.to_owned())
        } else {
            Err(ProviderError::Config(format!(
                "unknown Herdr endpoint {endpoint:?}: use \"default\" or an absolute socket path"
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

    /// A connection that `cancel` shuts down while it is open.
    struct Connection {
        reader: BufReader<UnixStream>,
        _open: OpenGuard,
        /// The request ID sent on it.
        id: String,
        opened: Instant,
        /// Bytes read so far.
        received: usize,
    }

    /// Log why a connection failed, so a close by Herdr can be told from
    /// one by this side.
    fn log_failure(id: &str, what: &str, received: usize, opened: Instant, cancel: &Cancel) {
        gst::debug!(
            CAT,
            "{id} failed: {what}, {received} B received, {} ms after open, cancel {}",
            opened.elapsed().as_millis(),
            cancel.is_cancelled()
        );
    }

    impl Connection {
        /// Connect and send one request; the write is bounded by `timeout`.
        fn open(
            socket: &Path,
            timeout: Duration,
            cancel: &Arc<Cancel>,
            id: String,
            method: &str,
            params: &serde_json::Value,
        ) -> Result<Self, ProviderError> {
            let opened = Instant::now();
            let mut stream = connect_now(socket).inspect_err(|error| {
                log_failure(&id, &format!("connect: {error}"), 0, opened, cancel);
            })?;
            let closer = stream.try_clone().map_err(|err| {
                log_failure(&id, &format!("clone: {:?}", err.kind()), 0, opened, cancel);
                unavailable(&err)
            })?;
            let open = cancel.open(Box::new(move || {
                // Already closed is fine: the reader sees the end either way.
                if let Err(err) = closer.shutdown(std::net::Shutdown::Both) {
                    drop(err);
                }
            }))?;
            stream.set_write_timeout(Some(timeout)).map_err(|err| {
                log_failure(
                    &id,
                    &format!("set_write_timeout: {:?}", err.kind()),
                    0,
                    opened,
                    cancel,
                );
                unavailable(&err)
            })?;
            let mut line =
                serde_json::to_vec(&json!({"id": id, "method": method, "params": params}))
                    .map_err(|_unencodable| {
                        ProviderError::Config("unencodable request".to_owned())
                    })?;
            line.push(b'\n');
            stream.write_all(&line).map_err(|err| {
                log_failure(&id, &format!("write: {:?}", err.kind()), 0, opened, cancel);
                if cancel.is_cancelled() {
                    ProviderError::Cancelled
                } else {
                    unavailable(&err)
                }
            })?;
            Ok(Self {
                reader: BufReader::new(stream),
                _open: open,
                id,
                opened,
                received: 0,
            })
        }

        fn failed(&self, what: &str, cancel: &Cancel) {
            log_failure(&self.id, what, self.received, self.opened, cancel);
        }

        /// Read until a whole line is in `buffer` (true) or `deadline`
        /// passes (false), however slowly the bytes come.
        fn read_line(
            &mut self,
            buffer: &mut Vec<u8>,
            deadline: Instant,
            cancel: &Cancel,
        ) -> Result<bool, ProviderError> {
            loop {
                let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(false);
                };
                if let Err(err) = self
                    .reader
                    .get_ref()
                    .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                {
                    // macOS refuses a read timeout once the peer has closed,
                    // even with its reply still unread. Herdr closes after
                    // every reply, and a closed peer never blocks a read:
                    // read on.
                    if err.kind() != ErrorKind::InvalidInput {
                        self.failed(&format!("set_read_timeout: {:?}", err.kind()), cancel);
                        return Err(unavailable(&err));
                    }
                }
                let available = match self.reader.fill_buf() {
                    Ok(available) => available,
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err)
                        if !cancel.is_cancelled()
                            && matches!(
                                err.kind(),
                                ErrorKind::WouldBlock | ErrorKind::TimedOut
                            ) =>
                    {
                        return Ok(false);
                    }
                    Err(err) => {
                        self.failed(&format!("{:?}", err.kind()), cancel);
                        return Err(if cancel.is_cancelled() {
                            ProviderError::Cancelled
                        } else {
                            unavailable(&err)
                        });
                    }
                };
                if available.is_empty() {
                    self.failed("eof", cancel);
                    return Err(if cancel.is_cancelled() {
                        ProviderError::Cancelled
                    } else {
                        ProviderError::Unavailable("closed")
                    });
                }
                let (used, done) = match available.iter().position(|byte| *byte == b'\n') {
                    Some(end) => (end + 1, true),
                    None => (available.len(), false),
                };
                buffer.extend_from_slice(available.get(..used).unwrap_or_default());
                self.reader.consume(used);
                self.received += used;
                if done {
                    return Ok(true);
                }
                if buffer.len() >= MAX_LINE {
                    self.failed("line too long", cancel);
                    return Err(ProviderError::Unavailable("bad-reply"));
                }
            }
        }
    }

    /// One request on its own connection: the whole exchange ends within
    /// `timeout`, or at once when `cancel` fires.
    fn request<T: serde::de::DeserializeOwned>(
        socket: &Path,
        timeout: Duration,
        cancel: &Arc<Cancel>,
        ids: &Ids,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<T, ProviderError> {
        let deadline = Instant::now() + timeout;
        let mut connection =
            Connection::open(socket, timeout, cancel, ids.next(method), method, params)?;
        let mut line = Vec::new();
        if !connection.read_line(&mut line, deadline, cancel)? {
            connection.failed("timeout", cancel);
            return Err(ProviderError::Unavailable("timeout"));
        }
        result(&line)
    }

    /// The Herdr TUI server and one pane on it.
    pub struct Herdr {
        socket: PathBuf,
        pane_id: String,
        timeout: Duration,
        /// The terminal behind the pane, learnt on the first connection.
        /// Another terminal under the same pane ID is not followed.
        terminal_id: Mutex<Option<String>>,
        ids: Arc<Ids>,
    }

    impl Herdr {
        pub fn new(
            endpoint: &str,
            pane_id: &str,
            timeout: Duration,
        ) -> Result<Self, ProviderError> {
            Ok(Self {
                socket: resolve_socket(endpoint)?,
                pane_id: pane_id.to_owned(),
                timeout,
                terminal_id: Mutex::new(None),
                ids: Arc::new(Ids::new()),
            })
        }
    }

    impl Provider for Herdr {
        fn connect(&self, cancel: &Arc<Cancel>) -> Result<Box<dyn Session>, ProviderError> {
            if self.pane_id.is_empty() {
                return Err(ProviderError::Config("no terminal-id selected".to_owned()));
            }
            let pane: PaneResult = request(
                &self.socket,
                self.timeout,
                cancel,
                &self.ids,
                "pane.get",
                &json!({"pane_id": self.pane_id}),
            )?;
            {
                let mut known = self
                    .terminal_id
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                match known.as_deref() {
                    Some(id) if id != pane.pane.terminal_id => {
                        return Err(ProviderError::Gone("replaced"));
                    }
                    Some(_) => {}
                    None => *known = Some(pane.pane.terminal_id.clone()),
                }
            }
            let mut session = HerdrSession {
                socket: self.socket.clone(),
                pane_id: self.pane_id.clone(),
                terminal_id: pane.pane.terminal_id.clone(),
                timeout: self.timeout,
                rect: None,
                rect_at: Instant::now(),
                rows: 0,
                widest: 0,
                events: subscribe(&self.socket, self.timeout, cancel, &self.ids, &self.pane_id)?,
                resubscribed: None,
                partial: Vec::new(),
                ids: Arc::clone(&self.ids),
            };
            session.rect = session.layout(cancel)?;
            session.rows = dimensions(&pane.pane, session.rect).1;
            Ok(Box::new(session))
        }

        fn list(&self, timeout: Duration) -> Result<Vec<Descriptor>, ProviderError> {
            let cancel = Arc::new(Cancel::default());
            let snapshot: SnapshotResult = request(
                &self.socket,
                timeout,
                &cancel,
                &self.ids,
                "session.snapshot",
                &json!({}),
            )?;
            let snapshot = snapshot.snapshot;
            Ok(snapshot
                .panes
                .iter()
                .map(|pane| {
                    let rect = snapshot
                        .layouts
                        .iter()
                        .find_map(|layout| rect_of(layout, &pane.pane_id));
                    let (columns, rows) = dimensions(pane, rect);
                    Descriptor {
                        id: pane.pane_id.clone(),
                        label: pane.label.as_deref().and_then(bounded_label),
                        app: pane.agent.as_deref().and_then(bounded_label),
                        status: pane.agent_status.as_deref().and_then(Status::parse),
                        columns,
                        rows,
                    }
                })
                .collect())
        }
    }

    fn subscribe(
        socket: &Path,
        timeout: Duration,
        cancel: &Arc<Cancel>,
        ids: &Ids,
        pane_id: &str,
    ) -> Result<Connection, ProviderError> {
        let deadline = Instant::now() + timeout;
        let mut connection = Connection::open(
            socket,
            timeout,
            cancel,
            ids.next("events.subscribe"),
            "events.subscribe",
            &json!({"subscriptions": [
                {"type": "pane.closed"},
                {"type": "pane.exited"},
                {"type": "pane.agent_status_changed", "pane_id": pane_id},
            ]}),
        )?;
        let mut line = Vec::new();
        if !connection.read_line(&mut line, deadline, cancel)? {
            connection.failed("timeout", cancel);
            return Err(ProviderError::Unavailable("timeout"));
        }
        let _started: serde_json::Value = result(&line)?;
        gst::debug!(CAT, "{} started", connection.id);
        Ok(connection)
    }

    struct HerdrSession {
        socket: PathBuf,
        pane_id: String,
        terminal_id: String,
        timeout: Duration,
        rect: Option<Rect>,
        /// When `rect` was read.
        rect_at: Instant,
        /// Rows at the last read, and the widest row seen at that height.
        rows: u16,
        widest: u16,
        events: Connection,
        /// When the subscription was last replaced.
        resubscribed: Option<Instant>,
        partial: Vec<u8>,
        ids: Arc<Ids>,
    }

    impl Drop for HerdrSession {
        fn drop(&mut self) {
            gst::debug!(
                CAT,
                "{} closed by this side: session over, {} ms after open",
                self.events.id,
                self.events.opened.elapsed().as_millis()
            );
        }
    }

    #[derive(serde::Deserialize)]
    struct Event {
        event: String,
        #[serde(default)]
        data: serde_json::Value,
    }

    impl HerdrSession {
        /// The pane's rectangle now.
        fn layout(&mut self, cancel: &Arc<Cancel>) -> Result<Option<Rect>, ProviderError> {
            self.rect_at = Instant::now();
            let layout: LayoutResult = request(
                &self.socket,
                self.timeout,
                cancel,
                &self.ids,
                "pane.layout",
                &json!({"pane_id": self.pane_id}),
            )?;
            Ok(rect_of(&layout.layout, &self.pane_id))
        }

        /// Replace a subscription Herdr closed, unless it keeps closing.
        fn resubscribe(&mut self, cancel: &Arc<Cancel>) -> Result<(), ProviderError> {
            let since = self.resubscribed.map(|at| at.elapsed());
            if since.is_some_and(|since| since < RESUBSCRIBE_AFTER) {
                gst::debug!(
                    CAT,
                    "{} closed again {} ms after resubscribing: a loss",
                    self.events.id,
                    since.unwrap_or_default().as_millis()
                );
                return Err(ProviderError::Unavailable("events-closed"));
            }
            self.partial.clear();
            let events = subscribe(&self.socket, self.timeout, cancel, &self.ids, &self.pane_id)?;
            gst::debug!(
                CAT,
                "{} replaces {}, which lasted {} ms",
                events.id,
                self.events.id,
                self.events.opened.elapsed().as_millis()
            );
            self.events = events;
            self.resubscribed = Some(Instant::now());
            Ok(())
        }

        fn event(&self, line: &[u8]) -> Option<ProviderEvent> {
            let Ok(event) = serde_json::from_slice::<Event>(line) else {
                // Herdr ends a subscription it cannot continue with an
                // error reply: name its code, the only reason it gives.
                let code = serde_json::from_slice::<super::Reply<serde_json::Value>>(line)
                    .ok()
                    .and_then(|reply| reply.error)
                    .map_or_else(|| "none".to_owned(), |error| error.code);
                gst::debug!(
                    CAT,
                    "{} sent a line that is not an event, error code {code}",
                    self.events.id
                );
                return None;
            };
            let data = &event.data;
            let ours = data.get("pane_id").and_then(serde_json::Value::as_str)
                == Some(self.pane_id.as_str());
            match event.event.replace('.', "_").as_str() {
                "pane_agent_status_changed" if ours => {
                    let agent = data.get("agent").and_then(serde_json::Value::as_str);
                    let status = data.get("agent_status").and_then(serde_json::Value::as_str);
                    let record = records(agent, status).remove(&None);
                    Some(ProviderEvent::Status { id: None, record })
                }
                "pane_exited" if ours => Some(ProviderEvent::Removed("exited")),
                "pane_closed" if ours => Some(ProviderEvent::Removed("closed")),
                _ => None,
            }
        }
    }

    impl Session for HerdrSession {
        fn poll(&mut self, cancel: &Arc<Cancel>) -> Result<Vec<ProviderEvent>, ProviderError> {
            // Read first, then confirm the pane still holds the same
            // terminal: a read from a replacement is never shown.
            let read = request::<ReadResult>(
                &self.socket,
                self.timeout,
                cancel,
                &self.ids,
                "pane.read",
                &json!({
                    "pane_id": self.pane_id,
                    "source": "visible",
                    "format": "ansi",
                    "strip_ansi": false,
                }),
            )?
            .read;
            let params = json!({"pane_id": self.pane_id});
            let pane: Pane = request::<PaneResult>(
                &self.socket,
                self.timeout,
                cancel,
                &self.ids,
                "pane.get",
                &params,
            )?
            .pane;
            if pane.terminal_id != self.terminal_id {
                return Err(ProviderError::Gone("replaced"));
            }
            if read.truncated {
                return Err(ProviderError::Unavailable("truncated"));
            }
            let (_, rows) = dimensions(&pane, self.rect);
            if rows != self.rows || self.rect_at.elapsed() >= LAYOUT_EVERY {
                let rect = self.layout(cancel)?;
                if rows != self.rows || rect != self.rect {
                    // A resize: measure the width afresh.
                    self.rect = rect;
                    self.rows = rows;
                    self.widest = 0;
                }
            }
            let (columns, rows) = dimensions(&pane, self.rect);
            // The rectangle can be stale or narrower than the terminal: never
            // clip what the read shows.
            let used = Screen::decode(&read.text, MAX_COLUMNS, rows).used_columns();
            self.widest = self.widest.max(used);
            let columns = columns.max(self.widest);
            let record = records(pane.agent.as_deref(), pane.agent_status.as_deref()).remove(&None);
            Ok(vec![
                ProviderEvent::Status { id: None, record },
                ProviderEvent::Screen(screen(&read, columns, rows)),
            ])
        }

        fn wait(
            &mut self,
            deadline: Instant,
            cancel: &Arc<Cancel>,
        ) -> Result<Vec<ProviderEvent>, ProviderError> {
            // Return with the first event, so changes reach the element at
            // once rather than at the next read.
            while !cancel.is_cancelled() && Instant::now() < deadline {
                let slice = (Instant::now() + SLICE).min(deadline);
                let mut partial = std::mem::take(&mut self.partial);
                match self.events.read_line(&mut partial, slice, cancel) {
                    Ok(true) => {
                        if let Some(event) = self.event(&partial) {
                            return Ok(vec![event]);
                        }
                    }
                    Ok(false) => self.partial = partial,
                    Err(ProviderError::Unavailable(_)) => {
                        // Events may have been missed: read the pane again.
                        self.resubscribe(cancel)?;
                        return self.poll(cancel);
                    }
                    Err(error) => return Err(error),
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
        use super::*;

        #[test]
        fn a_reply_is_read_after_the_host_closed() {
            let (client, mut host) = UnixStream::pair().expect("pair");
            let reply = b"{\"id\":\"x\",\"result\":{}}\n";
            host.write_all(reply).expect("reply");
            drop(host);
            let cancel = Arc::new(Cancel::default());
            let mut connection = Connection {
                reader: BufReader::new(client),
                _open: cancel.open(Box::new(|| {})).expect("open"),
                id: "test".to_owned(),
                opened: Instant::now(),
                received: 0,
            };
            let mut line = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(1);
            assert_eq!(connection.read_line(&mut line, deadline, &cancel), Ok(true));
            assert_eq!(line, reply);
            line.clear();
            assert_eq!(
                connection.read_line(&mut line, deadline, &cancel),
                Err(ProviderError::Unavailable("closed"))
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/herdr");

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{FIXTURES}/{name}")).expect("fixture")
    }

    fn read(name: &str) -> Read {
        result::<ReadResult>(&fixture(name)).expect("read").read
    }

    #[test]
    fn an_erased_line_disappears_from_the_next_read() {
        let before = screen(&read("pane-read-before-erase.json"), 80, 23);
        let after = screen(&read("pane-read-after-erase.json"), 80, 23);
        assert_eq!(before.row_text(3), "TO BE ERASED");
        assert_eq!(after.row_text(3), "", "the erased row is blank");
        assert_eq!(
            after.row_text(4),
            "counter:    19",
            "rows below keep their place"
        );
        assert_eq!(after.row_text(5), "done, idle");
        assert_eq!(
            before.row_text(5),
            "",
            "nothing carried over from a previous read"
        );
        assert_eq!(after.rows(), 23);
    }

    #[test]
    fn a_full_screen_program_keeps_leading_blank_rows() {
        let screen = screen(&read("pane-read-fullscreen.json"), 80, 23);
        assert_eq!(screen.row_text(0), "");
        assert_eq!(screen.row_text(20), "#!/bin/sh");
        assert_eq!(screen.row_text(22), "demo.sh (END)");
    }

    #[test]
    fn colours_and_serbian_text_survive_a_read() {
        let screen = screen(&read("pane-read-before-erase.json"), 80, 23);
        assert!(screen.row_text(1).contains("Čačak Đurđevdan šž"));
        assert!(screen.row_text(1).contains("Ћирилица Љубав Џеп"));
        assert_eq!(screen.row_text(2), "wide: 中文 ok");
        let red = screen.cell(0, 0).expect("cell").style;
        assert_eq!(red.fg, crate::screen::Color::Indexed(1));
    }

    #[test]
    fn dimensions_come_from_rows_and_the_rectangle() {
        let pane = result::<PaneResult>(&fixture("pane-get.json"))
            .expect("pane")
            .pane;
        let layout = result::<LayoutResult>(&fixture("pane-layout-split.json"))
            .expect("layout")
            .layout;
        assert_eq!(dimensions(&pane, rect_of(&layout, "w1:p1")), (80, 23));
        assert_eq!(dimensions(&pane, None), (80, 23));
    }

    #[test]
    fn status_maps_to_the_default_record_without_titles() {
        let pane = result::<PaneResult>(&fixture("pane-get.json"))
            .expect("pane")
            .pane;
        let records = records(pane.agent.as_deref(), pane.agent_status.as_deref());
        let record = records.get(&None).expect("default record");
        assert_eq!(record.status, Status::Working);
        assert_eq!(record.app.as_deref(), Some("demo"));
        assert!(super::records(Some("demo"), Some("unknown")).is_empty());
    }

    #[test]
    fn unknown_panes_are_gone() {
        let error = result::<ReadResult>(&fixture("pane-not-found.json")).expect_err("error");
        assert_eq!(error, ProviderError::Gone("not-found"));
    }

    #[test]
    fn snapshots_list_panes() {
        let snapshot = result::<SnapshotResult>(&fixture("session-snapshot.json"))
            .expect("snapshot")
            .snapshot;
        let ids: Vec<_> = snapshot
            .panes
            .iter()
            .map(|pane| pane.pane_id.as_str())
            .collect();
        assert_eq!(ids, ["w1:p1", "w1:p2"]);
        assert!(rect_of(&snapshot.layouts[0], "w1:p2").is_some());
    }
}
