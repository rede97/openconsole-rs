use crate::history::{self, Boundary};
use openconsole_rs_core::{Activity, Attachment, CommandState, Console, Output, Status};
use openconsole_rs_protocol::pipe::{self, Listener, Session};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::{self, ScopedJoinHandle};
use std::time::{Duration, Instant};

pub(crate) struct Sink;

#[derive(Default)]
struct Framing {
    scrollback: bool,
    activity: bool,
}

// There is exactly one data connection per process. Lock order: console ->
// OUTPUT. Never call the host or do pipe I/O while holding this queue lock.
#[derive(Default)]
struct Queue {
    bytes: Vec<u8>,
    live_bytes: usize,
    sending: bool,
    closed: bool,
    framing: Framing,
    pending: bool,
    last: Option<Boundary>,
}

impl Queue {
    // VT, activity and history records share the same bounded live backlog.
    fn charge_live(&mut self, cost: usize) -> bool {
        if cost > (2 << 20) - self.live_bytes {
            self.closed = true;
            return false;
        }
        self.live_bytes += cost;
        true
    }
}

static OUTPUT: Mutex<Queue> = Mutex::new(Queue {
    bytes: Vec::new(),
    live_bytes: 0,
    sending: false,
    closed: true,
    framing: Framing {
        scrollback: false,
        activity: false,
    },
    pending: false,
    last: None,
});
static CHANGED: Condvar = Condvar::new();

impl Output for Sink {
    fn enqueue(&self, data: &[u8], snapshot: bool) -> bool {
        let len = data.len();
        let mut q = OUTPUT.lock().unwrap();
        if q.closed || len == 0 {
            return !q.closed;
        }
        // A pathological client must not stall a shell or grow an unbounded log.
        // On overflow disconnect it: the next attach always gets a new snapshot.
        // The first live write may arrive before the writer has taken a large
        // snapshot. Its 2 MiB budget must not include that snapshot.
        let framed = q.framing.scrollback || q.framing.activity;
        let cost = len.saturating_add(if framed { 4 } else { 0 });
        if snapshot {
            q.closed = cost > (16_usize << 20).saturating_sub(q.bytes.len());
        } else {
            q.charge_live(cost);
        }
        if !q.closed {
            if framed {
                // Never inject markers into raw VT: an application can emit any escape sequence.
                q.bytes.extend_from_slice(&(len as u32).to_le_bytes());
                q.pending = q.framing.scrollback;
            }
            q.bytes.extend_from_slice(data);
        }
        CHANGED.notify_one();
        !q.closed
    }

    fn activity(&self, kind: u8, percent: u8, initial: bool) -> bool {
        let mut q = OUTPUT.lock().unwrap();
        if !q.framing.activity || q.closed {
            return !q.closed;
        }
        if q.charge_live(8) {
            q.bytes.extend_from_slice(&u32::MAX.to_le_bytes());
            q.bytes
                .extend_from_slice(&[kind, percent, initial as u8, 0]);
        }
        CHANGED.notify_one();
        !q.closed
    }

    // Called with LockConsole held after native capture, before the next writer.
    // The stream writer can split a record anywhere, but cannot reorder records.
    fn boundary(&self) {
        let mut q = OUTPUT.lock().unwrap();
        if !q.framing.scrollback || q.closed {
            return;
        }
        let mark = history::boundary();
        if !q.pending && q.last == Some(mark) {
            return;
        }
        const BYTES: usize = 4 + 4 * 8;
        if q.charge_live(BYTES) {
            q.bytes.extend_from_slice(&0u32.to_le_bytes());
            for n in [
                mark.sequence,
                mark.generation,
                mark.oldest_line_id,
                mark.next_line_id,
            ] {
                q.bytes.extend_from_slice(&n.to_le_bytes());
            }
            q.pending = false;
            q.last = Some(mark);
        }
        CHANGED.notify_one();
    }

    fn abort(&self) {
        OUTPUT.lock().unwrap().closed = true;
        CHANGED.notify_all();
    }

    fn drain(&self) {
        // Final ConDrv teardown only. The writer does not require the console lock.
        let mut q = OUTPUT.lock().unwrap();
        CHANGED.notify_all();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !q.closed && (q.sending || !q.bytes.is_empty()) {
            let (next, timeout) = CHANGED
                .wait_timeout(q, deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            q = next;
            if timeout.timed_out() {
                break;
            }
        }
    }
}

fn write_stream(stream: &Listener) {
    let mut buf = Vec::new();
    loop {
        let mut q = OUTPUT.lock().unwrap();
        q.sending = false;
        CHANGED.notify_all();
        q = CHANGED
            .wait_while(q, |q| !q.closed && q.bytes.is_empty())
            .unwrap();
        if q.closed {
            break;
        }
        std::mem::swap(&mut buf, &mut q.bytes);
        q.live_bytes = 0;
        q.sending = true;
        drop(q);
        if stream.write_all(&buf, 3000).is_err() {
            break;
        }
        if buf.capacity() > 256 * 1024 {
            buf = Vec::new();
        } else {
            buf.clear();
        }
    }
    stream.disconnect();
}

fn read_stream(stream: &Listener, attachment: &Attachment<'_>, mut deadline: Option<Instant>) {
    // Only the reader ever calls back into the console. During final teardown
    // the host can hold LockConsole while waiting for the writer to drain.
    let mut buf = [0u8; 4096];
    loop {
        let timeout = if let Some(end) = deadline {
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                // Rechecked under LockConsole in case a frame just committed.
                attachment.snapshot_timeout();
                deadline = None;
                continue;
            }
            remaining.as_millis().max(1) as u32
        } else {
            u32::MAX
        };
        match stream.read(&mut buf, timeout) {
            Ok(0) => break,
            Ok(n) => {
                if attachment.input(&buf[..n]).is_err() {
                    break;
                }
            }
            Err(e) if deadline.is_some() && e.kind() == io::ErrorKind::TimedOut => continue,
            Err(_) => break,
        }
    }
}

#[derive(PartialEq)]
enum Seat {
    Reserved,
    Attached,
    Cancelled,
}

struct Connection<'s> {
    stream: Arc<Listener>,
    seat: Arc<Mutex<Seat>>,
    pump: ScopedJoinHandle<'s, ()>,
}

// Owned by the pump until both directions have stopped, including spawn errors.
struct ResetQueue;

impl Drop for ResetQueue {
    fn drop(&mut self) {
        *OUTPUT.lock().unwrap() = Queue {
            closed: true,
            ..Queue::default()
        };
    }
}

impl<'s> Connection<'s> {
    fn start<'env: 's>(
        scope: &'s thread::Scope<'s, 'env>,
        console: &'static Console,
        session: Session<'s>,
        pid: u32,
        stream: Listener,
        size: Option<Grid>,
        framing: Framing,
    ) -> io::Result<Self> {
        let stream = Arc::new(stream);
        let reader = stream.clone();
        let seat = Arc::new(Mutex::new(Seat::Reserved));
        let state = seat.clone();
        let pump = thread::Builder::new().spawn_scoped(scope, move || {
            if reader
                .connect_unless(session, Some(pid), 5000, || {
                    *state.lock().unwrap() == Seat::Cancelled
                })
                .is_err()
            {
                return;
            }
            // Serialize the initial grid commit with explicit resize and detach.
            let mut phase = state.lock().unwrap();
            if *phase == Seat::Cancelled {
                return;
            }
            *OUTPUT.lock().unwrap() = Queue {
                framing,
                ..Queue::default()
            };
            // Drop the native seat before discarding its queue.
            let _reset = ResetQueue;
            let Ok(attachment) = console.attach(size.map(|s| (s.cols, s.rows))) else {
                reader.disconnect();
                return;
            };
            *phase = Seat::Attached;
            drop(phase);
            // The kernel can defer the snapshot across a partial frame.
            let deadline = OUTPUT
                .lock()
                .unwrap()
                .bytes
                .is_empty()
                .then(|| Instant::now() + Duration::from_millis(250));
            thread::scope(|scope| {
                let Ok(_writer) =
                    thread::Builder::new().spawn_scoped(scope, || write_stream(&reader))
                else {
                    reader.disconnect();
                    return;
                };
                read_stream(&reader, &attachment, deadline);
                Sink.abort();
            });
        })?;
        Ok(Self { stream, seat, pump })
    }

    fn attached(&self) -> bool {
        *self.seat.lock().unwrap() == Seat::Attached
    }

    fn stop(self) {
        *self.seat.lock().unwrap() = Seat::Cancelled;
        self.stream.disconnect();
        let _ = self.pump.join();
    }
}

const CONTROL_MS: u32 = 1500;
type RpcError = (i32, &'static str);
const INVALID: RpcError = (-32602, "invalid params");
const NOT_READY: RpcError = (-32002, "console not ready");

fn request(pipe: &Listener) -> Result<Value, RpcError> {
    let deadline = Instant::now() + Duration::from_millis(CONTROL_MS.into());
    let mut buf = [0; 4096];
    let mut used = 0;
    while used < buf.len() {
        let left = deadline
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if left == 0 {
            break;
        }
        let n = pipe
            .read(&mut buf[used..], left)
            .map_err(|_| (-32700, "read failed"))?;
        if n == 0 {
            break;
        }
        used += n;
        if buf[used - n..used].contains(&b'\n') {
            return serde_json::from_slice(&buf[..used]).map_err(|_| (-32700, "invalid JSON"));
        }
    }
    Err((-32600, "expected one request of at most 4096 bytes"))
}

struct Grid {
    cols: i32,
    rows: i32,
}

fn grid(params: &Value) -> Result<Grid, RpcError> {
    let cols = params["cols"]
        .as_u64()
        .filter(|n| (2..=500).contains(n))
        .ok_or(INVALID)?;
    let rows = params["rows"]
        .as_u64()
        .filter(|n| (2..=300).contains(n))
        .ok_or(INVALID)?;
    Ok(Grid {
        cols: cols as i32,
        rows: rows as i32,
    })
}

// A PID or pipe name can be reused after exit. This public identifier is
// scoped to one host lifetime; it does not replace pipe authentication.
fn session_id() -> Result<&'static str, RpcError> {
    static ID: LazyLock<Option<String>> = LazyLock::new(|| {
        let random = openconsole_rs_protocol::generate_key().ok()?;
        let id = u128::from_le_bytes(random[..16].try_into().unwrap());
        Some(format!("{id:032x}"))
    });
    ID.as_deref()
        .ok_or((-32000, "session identity unavailable"))
}

// Read-only transfers never acquire the interactive seat.
enum Source {
    History(Option<usize>),
    Page {
        id: &'static str,
        generation: u64,
        before: u64,
        rows: usize,
    },
    Snapshot,
}

// A reader can issue its next page as soon as it sees the zero-length
// terminator, before the previous worker has closed the single pipe instance.
// Synchronize that last handoff only, never the export or the console lock.
struct Closing {
    active: Mutex<bool>,
    done: Condvar,
}

impl Closing {
    const fn new() -> Self {
        Self {
            active: Mutex::new(false),
            done: Condvar::new(),
        }
    }

    fn reserve(&self, session: Session<'_>, channel: &str) -> Result<Listener, RpcError> {
        let (active, _) = self
            .done
            .wait_timeout_while(
                self.active.lock().unwrap(),
                Duration::from_millis(100),
                |active| *active,
            )
            .unwrap();
        if *active {
            return Err((-32004, "export busy"));
        }
        Listener::new(session, channel).map_err(|_| (-32004, "export busy"))
    }

    fn finish(&self, stream: Listener) -> io::Result<()> {
        *self.active.lock().unwrap() = true;
        let result = stream.write_all(&0u32.to_le_bytes(), 3000);
        // CloseHandle lets the reader drain queued bytes. DisconnectNamedPipe
        // would discard them, and waiting for EOF would delay the next page.
        drop(stream);
        *self.active.lock().unwrap() = false;
        self.done.notify_one();
        result
    }
}

struct Export {
    stream: Listener,
    closing: &'static Closing,
    source: Source,
    json: bool,
}

impl Export {
    fn reserve(session: Session<'_>, params: &Value, snapshot: bool) -> Result<Self, RpcError> {
        let format = params
            .get("format")
            .map(Value::as_str)
            .unwrap_or(Some("text"))
            .ok_or(INVALID)?;
        let json = match format {
            "text" => false,
            "json" | "lines" => true,
            _ => return Err(INVALID),
        };
        let limit = params
            .get("limit")
            .map(|value| {
                value
                    .as_u64()
                    .filter(|&n| n > 0 && n <= pipe::MAX_HISTORY_BYTES as u64)
                    .map(|n| n as usize)
                    .ok_or(INVALID)
            })
            .transpose()?;
        let (channel, source) = if format == "lines" {
            if snapshot || limit.is_some() || !history::enabled() {
                return Err(INVALID);
            }
            let id = session_id()?;
            if params["session_id"].as_str() != Some(id) {
                return Err((-32005, "session changed"));
            }
            let generation = params["generation"].as_u64().ok_or(INVALID)?;
            let before = params["before"].as_u64().ok_or(INVALID)?;
            let rows = params["rows"]
                .as_u64()
                .filter(|n| (1..=128).contains(n))
                .ok_or(INVALID)? as usize;
            (
                "hist",
                Source::Page {
                    id,
                    generation,
                    before,
                    rows,
                },
            )
        } else if snapshot {
            if limit.is_some() {
                return Err(INVALID);
            }
            ("snap", Source::Snapshot)
        } else {
            ("hist", Source::History(limit))
        };
        static HISTORY: Closing = Closing::new();
        static SNAPSHOT: Closing = Closing::new();
        let closing = if snapshot { &SNAPSHOT } else { &HISTORY };
        let stream = closing.reserve(session, channel)?;
        Ok(Self {
            stream,
            closing,
            source,
            json,
        })
    }

    fn send(self, console: &Console, session: Session<'_>, pid: u32) -> io::Result<()> {
        self.stream.connect(session, Some(pid), 5000)?;
        let mut out = io::BufWriter::with_capacity(pipe::HISTORY_CHUNK, ExportWriter(&self.stream));
        match self.source {
            Source::History(limit) => crate::history::view(limit).write(&mut out, self.json)?,
            Source::Page {
                id,
                generation,
                before,
                rows,
            } => history::write_page(&mut out, id, generation, before, rows)?,
            Source::Snapshot => {
                let screen = console.snapshot()?;
                if self.json {
                    let (cols, rows) = screen.size();
                    let (x, y, visible) = screen.cursor();
                    let page = if screen.alternate() {
                        "alternate"
                    } else {
                        "main"
                    };
                    write!(
                        out,
                        r#"{{"cols":{cols},"rows":{rows},"page":"{page}","cursor":{{"x":{x},"y":{y},"visible":{visible}}},"text":"#
                    )?;
                    serde_json::to_writer(&mut out, screen.text())?;
                    out.write_all(b"}\n")?;
                } else {
                    out.write_all(screen.text().as_bytes())?;
                }
            }
        }
        out.flush()?;
        drop(out);
        self.closing.finish(self.stream)
    }
}

struct ExportWriter<'a>(&'a Listener);

impl Write for ExportWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(pipe::HISTORY_CHUNK);
        if n != 0 {
            self.0.write_all(&(n as u32).to_le_bytes(), 3000)?;
            self.0.write_all(&bytes[..n], 3000)?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        // Writes above are synchronous; there is no additional buffer here.
        Ok(())
    }
}

enum Action {
    None,
    Attach(Listener, Option<Grid>, Framing),
    Export(Export),
    Terminate,
}

fn telemetry(status: &Status) -> Value {
    let kind = match status.activity {
        Activity::Idle => "idle",
        Activity::Progress => "progress",
        Activity::Error => "error",
        Activity::Indeterminate => "busy",
        Activity::Paused => "paused",
        Activity::Succeeded => "success",
        Activity::Failed => "failure",
        Activity::Finished => "finished",
    };
    let state = match status.command {
        CommandState::Unknown => "unknown",
        CommandState::Running => "running",
        CommandState::Succeeded => "success",
        CommandState::Failed => "failure",
        CommandState::Finished => "finished",
    };
    json!({
        "activity": {"kind": kind, "percent": status.percent()},
        "command": {"state": state, "exit_code": status.exit_code()},
        "vt": {
            "bytes_total": status.vt_bytes,
            "bytes_per_second": status.vt_bytes_per_second,
            "last_output_ms_ago": status.last_output_ms_ago(),
        }
    })
}

fn handle(
    console: &Console,
    session: Session<'_>,
    active: &mut Option<Connection>,
    req: &Value,
) -> Result<(Value, Action), RpcError> {
    let params = &req["params"];
    if req["jsonrpc"] != "2.0" || !req["id"].is_number() || !req["method"].is_string() {
        return Err((-32600, "expected JSON-RPC 2.0 request with numeric id"));
    }
    if !params.is_null() && !params.is_object() {
        return Err(INVALID);
    }
    if active.as_ref().is_some_and(|c| c.pump.is_finished()) {
        active.take().unwrap().stop();
    }
    let mut action = Action::None;
    let result = match req["method"].as_str().unwrap() {
        "session.info" | "session.attach" | "session.history" | "session.snapshot" => {
            // Observe attachment and grid on the same side of the resize commit.
            let phase = active.as_ref().map(|c| c.seat.lock().unwrap());
            let status = console.status().map_err(|_| NOT_READY)?;
            let mut scrollback = None;
            let mut activity = false;
            if req["method"] == "session.history" || req["method"] == "session.snapshot" {
                action = Action::Export(Export::reserve(
                    session,
                    params,
                    req["method"] == "session.snapshot",
                )?);
            } else if req["method"] == "session.attach" {
                if active.is_some() {
                    return Err((-32001, "session already attached"));
                }
                let requested = if params.get("cols").is_some() || params.get("rows").is_some() {
                    Some(grid(params)?)
                } else {
                    None
                };
                if let Some(version) = params.get("scrollback") {
                    if version.as_u64() != Some(1) {
                        return Err(INVALID);
                    }
                    if history::enabled() {
                        scrollback = Some(session_id()?);
                    }
                }
                if let Some(version) = params.get("activity") {
                    if version.as_u64() != Some(1) {
                        return Err(INVALID);
                    }
                    activity = true;
                }
                let stream =
                    Listener::new(session, "vt").map_err(|_| (-32000, "cannot reserve VT pipe"))?;
                let framing = Framing {
                    scrollback: scrollback.is_some(),
                    activity,
                };
                action = Action::Attach(stream, requested, framing);
            }
            let mut info = json!({
                "name":session.name, "namespace":session.scope.name(), "owner":session.scope.owner(),
                "auth":session.auth_mode(), "pid":std::process::id(),
                "cols":status.cols, "rows":status.rows, "attached":phase.as_deref() == Some(&Seat::Attached),
                "history":history::info()
            });
            if req["method"] == "session.info" {
                info["telemetry"] = telemetry(&status);
            }
            if let Some(id) = scrollback {
                info["scrollback"] = json!({"version":1, "session_id":id});
            }
            if activity {
                info["activity"] = json!(1);
            }
            info
        }
        "session.resize" => {
            let size = grid(params)?;
            if active.as_ref().is_some_and(|c| !c.attached()) {
                return Err((-32001, "attach in progress"));
            }
            if console.resize(size.cols, size.rows).is_err() {
                return Err((-32003, "resize failed"));
            }
            Value::Bool(true)
        }
        "session.detach" => {
            if let Some(c) = active.take() {
                c.stop();
            }
            Value::Bool(true)
        }
        "session.terminate" => {
            action = Action::Terminate;
            Value::Bool(true)
        }
        _ => return Err((-32601, "unknown session method")),
    };
    Ok((result, action))
}

pub fn serve(console: &'static Console, session: Session<'_>, ctl: Listener) -> ! {
    thread::scope(|scope| serve_control(scope, console, session, ctl))
}

fn serve_control<'s, 'env: 's>(
    scope: &'s thread::Scope<'s, 'env>,
    console: &'static Console,
    session: Session<'s>,
    ctl: Listener,
) -> ! {
    let mut active = None;
    loop {
        let Ok(pid) = ctl.connect(session, None, u32::MAX) else {
            continue;
        };
        let mut id = Value::Null;
        let response = request(&ctl).and_then(|req| {
            if req["id"].is_number() {
                id = req["id"].clone();
            }
            handle(console, session, &mut active, &req)
        });
        let (reply, action) = match response {
            Ok((result, action)) => (json!({"jsonrpc":"2.0","id":id,"result":result}), action),
            Err((code, message)) => (
                json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}),
                Action::None,
            ),
        };
        let sent = ctl
            .write_all(format!("{reply}\n").as_bytes(), CONTROL_MS)
            .is_ok();
        if sent {
            // DisconnectNamedPipe discards unread data. Wait for the peer to
            // close after its single reply, bounded even for a stalled peer.
            let _ = ctl.read(&mut [0], CONTROL_MS);
        }
        ctl.disconnect();
        match action {
            Action::Attach(stream, size, framing) if sent => {
                active =
                    Connection::start(scope, console, session, pid, stream, size, framing).ok();
            }
            Action::Export(export) if sent => {
                // The named pipe permits only one outstanding transfer.
                // On failure the reader sees EOF without the final marker.
                let _ = thread::Builder::new().spawn_scoped(scope, move || {
                    let _ = export.send(console, session, pid);
                });
            }
            Action::Terminate => console.terminate(),
            _ => {}
        }
    }
}
