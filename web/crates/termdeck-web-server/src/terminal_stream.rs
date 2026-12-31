use crate::auth_http::HttpAuth;
use crate::output_journal::{AsyncJournal, primary_pipe_sink_alive};
use crate::terminal_http::{
    InputDecision, InputOutcome, MAX_CAPTURE_HISTORY_LINES, MAX_TERMINAL_INPUT_BYTES,
    TerminalControlView, TerminalError, TerminalService,
};
use asupersync::Cx;
use asupersync::bytes::Bytes;
use asupersync::channel::{mpsc, oneshot};
use asupersync::io::ext::AsyncBufReadExt;
use asupersync::io::{AsyncWriteExt, BufReader};
use asupersync::net::TcpStream;
use asupersync::process::{Child, ChildStdin, ChildStdout, Stdio};
use asupersync::runtime::{JoinHandle, RuntimeHandle, spawn_blocking};
use asupersync::time::{MissedTickBehavior, interval, sleep, sleep_until, timeout, wall_now};
use asupersync::types::Time;
use asupersync::web::websocket::{CloseReason, Message, ServerWebSocket};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;
use std::time::{Duration, Instant};
use termdeck_web_auth::SessionContext;

const HELLO_TIMEOUT: Duration = Duration::from_secs(20);
const WEBSOCKET_SEND_TIMEOUT: Duration = Duration::from_secs(15);
const REVOKED_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_CLIENT_TEXT_BYTES: usize = 4 * 1024;
const MAX_CONTROL_COMMAND_BYTES: usize = 256 * 1024;
const MAX_CONTROL_NOTIFICATION_LINE_BYTES: usize = 256 * 1024;
// A joined tmux history line can contain every retained wrapped row. Keep the
// wire, reply and replay limits finite while admitting the configured history
// depth at the largest accepted grid. Commands retain their smaller limit.
const MAX_CONTROL_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONTROL_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_REPLAY_BYTES: usize = 8 * 1024 * 1024;
const MAX_INITIAL_REPLAY_HISTORY_LINES: usize = MAX_CAPTURE_HISTORY_LINES as usize;
const MAX_INITIAL_REPLAY_JOINED_CELLS: usize =
    MAX_INITIAL_REPLAY_HISTORY_LINES * MAX_COLUMNS as usize;
const CONTROL_REQUEST_CAPACITY: usize = 64;
// Viewer output is bounded by queued bytes, not by tmux line count: a burst of
// small `%output` lines must not disconnect a healthy browser while the stream
// task awaits one input round trip or one WebSocket send.
const MAX_PENDING_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
// Output already queued behind a send is coalesced into one browser frame.
const MAX_OUTPUT_FRAME_BYTES: usize = 256 * 1024;
// Preallocated reusable output batch buffer capacity to avoid per-frame allocs.
const OUTPUT_BUFFER_INITIAL_CAPACITY: usize = 64 * 1024;
// Leading-edge immediate / trailing-edge 16ms (60 Hz) burst pacing (adapted from
// t3code OutputProtocol): idle interactive echoes flush with 0ms latency regardless
// of size, while subsequent burst chunks within 16ms coalesce into 64 KiB frames
// (improving permessage-deflate compression and cutting browser renders 10-50x).
// DEC ?2026h synchronized frames hold up to 16ms waiting for ?2026l.
const BURST_FLUSH_THRESHOLD_BYTES: usize = 64 * 1024;
const OUTPUT_COALESCE_WINDOW: Duration = Duration::from_millis(16);
const SYNC_OUTPUT_MAX_HOLD: Duration = Duration::from_millis(16);
const SYNC_OUTPUT_START: &[u8] = b"\x1b[?2026h";
const SYNC_OUTPUT_END: &[u8] = b"\x1b[?2026l";
// Client-paced output flow-control window (adapted from t3code OutputProtocol):
// caps unacknowledged in-flight output bytes so heavy 60 Hz TUI floods cannot
// saturate xterm.js or delay input ACKs / keystroke echoes. When a burst exceeds
// FLOW_OVERFLOW_COLLAPSE_BYTES while the window is closed, intermediate frames
// collapse into one atomic visible repaint (alternate screen) or resync.
const FLOW_INITIAL_WINDOW_BYTES: usize = 32 * 1024;
const FLOW_MIN_WINDOW_BYTES: usize = 16 * 1024;
const FLOW_MAX_WINDOW_BYTES: usize = 96 * 1024;
const FLOW_ALT_COLLAPSE_BYTES: usize = 32 * 1024;
const FLOW_NORMAL_COLLAPSE_BYTES: usize = 512 * 1024;
const FLOW_TARGET_ACK_MS: u128 = 28;
const FLOW_STALL_TIMEOUT: Duration = Duration::from_secs(1);
const INPUT_CONTROL_SPAWN_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_INPUT_CONTROL_SPAWN_ATTEMPTS: u8 = 2;
const INTERACTIVE_ECHO_BOOST: Duration = Duration::from_millis(80);
// Non-output notifications are charged against the same byte bound.
const NOTIFICATION_COST_BYTES: usize = 64;
// One control line may carry a short, fixed tmux command list.
const MAX_COMMAND_BLOCKS: usize = 8;
// tmux emits short SGR parameter groups; longer ones are not replayed.
const MAX_SGR_GROUP_BYTES: usize = 64;
const SGR_ATTRIBUTE_SLOTS: usize = 9;
const INPUT_CHUNK_BYTES: usize = 4 * 1024;
const MIN_COLUMNS: u16 = 2;
const MAX_COLUMNS: u16 = 1_000;
const MIN_ROWS: u16 = 2;
const MAX_ROWS: u16 = 500;
const INPUT_FRAME_TYPE: u8 = 1;
const CTRL_L: &[u8] = b"\x0c";
const MOUSE_WHEEL_FRAME_TYPE: u8 = 2;
const APPLICATION_SCROLL_FRAME_TYPE: u8 = 3;
const MAX_APPLICATION_SCROLL_PAGES: usize = 8;
const MAX_MOUSE_WHEEL_BYTES: usize = 64;
const MAX_MOUSE_WHEEL_REPORTS: usize = 8;
const MOUSE_REPORTING_FORMAT: &str =
    "#{||:#{mouse_standard_flag},#{||:#{mouse_button_flag},#{mouse_all_flag}}}";
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
// An idle viewer must lose access too; controller lease heartbeats alone do
// not observe logout, device revocation or authentication expiry.
const SESSION_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const CONTROL_MODE_ARGUMENT: &str = "-C";
const CONTROL_FLAGS_VIEWER: &str = "active-pane,ignore-size,no-detach-on-destroy";
const CONTROL_FLAGS_WRITER: &str = "active-pane,!ignore-size,no-detach-on-destroy";
const CONTROL_FLAGS_INPUT: &str = "ignore-size,no-detach-on-destroy,no-output";
const PANE_STATE_FORMAT: &str = "#{pane_id}\t#{pane_pid}\t#{pane_width}\t#{pane_height}\t#{alternate_on}\t#{pane_dead}\t#{cursor_x}\t#{cursor_y}\t#{cursor_flag}\t#{keypad_cursor_flag}\t#{wrap_flag}\t#{insert_flag}\t#{origin_flag}\t#{mouse_standard_flag}\t#{mouse_button_flag}\t#{mouse_all_flag}\t#{mouse_sgr_flag}\t#{bracket_paste_flag}\t#{history_size}";

async fn pipe_sink_alive(root: PathBuf, journal_id: String) -> bool {
    spawn_blocking(move || primary_pipe_sink_alive(&root, &journal_id)).await
}

async fn try_recv_ready(
    cx: &Cx,
    socket: &mut ServerWebSocket<TcpStream>,
) -> Option<Result<Option<Message>, ()>> {
    let mut fut = pin!(socket.recv(cx));
    std::future::poll_fn(|task_cx| match fut.as_mut().poll(task_cx) {
        Poll::Ready(result) => Poll::Ready(Some(result.map_err(|_| ()))),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

enum Select2<A, B> {
    First(A),
    Second(B),
}

async fn select2_biased<A, B>(a: A, b: B) -> Select2<A::Output, B::Output>
where
    A: Future,
    B: Future,
{
    let mut a = pin!(a);
    let mut b = pin!(b);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(Select2::First(v));
        }
        if let Poll::Ready(v) = b.as_mut().poll(cx) {
            return Poll::Ready(Select2::Second(v));
        }
        Poll::Pending
    })
    .await
}

enum Select3<A, B, C> {
    First(A),
    Second(B),
    Third(C),
}

async fn select3_biased<A, B, C>(a: A, b: B, c: C) -> Select3<A::Output, B::Output, C::Output>
where
    A: Future,
    B: Future,
    C: Future,
{
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut c = pin!(c);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(Select3::First(v));
        }
        if let Poll::Ready(v) = b.as_mut().poll(cx) {
            return Poll::Ready(Select3::Second(v));
        }
        if let Poll::Ready(v) = c.as_mut().poll(cx) {
            return Poll::Ready(Select3::Third(v));
        }
        Poll::Pending
    })
    .await
}

enum Select6<A, B, C, D, E, F> {
    First(A),
    Second(B),
    Third(C),
    Fourth(D),
    Fifth(E),
    Sixth(F),
}

async fn select6_biased<A, B, C, D, E, F>(
    a: A,
    b: B,
    c: C,
    d: D,
    e: E,
    f: F,
) -> Select6<A::Output, B::Output, C::Output, D::Output, E::Output, F::Output>
where
    A: Future,
    B: Future,
    C: Future,
    D: Future,
    E: Future,
    F: Future,
{
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut c = pin!(c);
    let mut d = pin!(d);
    let mut e = pin!(e);
    let mut f = pin!(f);
    std::future::poll_fn(|cx| {
        if let Poll::Ready(v) = a.as_mut().poll(cx) {
            return Poll::Ready(Select6::First(v));
        }
        if let Poll::Ready(v) = b.as_mut().poll(cx) {
            return Poll::Ready(Select6::Second(v));
        }
        if let Poll::Ready(v) = c.as_mut().poll(cx) {
            return Poll::Ready(Select6::Third(v));
        }
        if let Poll::Ready(v) = d.as_mut().poll(cx) {
            return Poll::Ready(Select6::Fourth(v));
        }
        if let Poll::Ready(v) = e.as_mut().poll(cx) {
            return Poll::Ready(Select6::Fifth(v));
        }
        if let Poll::Ready(v) = f.as_mut().poll(cx) {
            return Poll::Ready(Select6::Sixth(v));
        }
        Poll::Pending
    })
    .await
}

async fn join2<A, B>(a: A, b: B) -> (A::Output, B::Output)
where
    A: Future,
    B: Future,
{
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut out_a = None;
    let mut out_b = None;
    std::future::poll_fn(|cx| {
        if out_a.is_none()
            && let Poll::Ready(v) = a.as_mut().poll(cx)
        {
            out_a = Some(v);
        }
        if out_b.is_none()
            && let Poll::Ready(v) = b.as_mut().poll(cx)
        {
            out_b = Some(v);
        }
        if out_a.is_some() && out_b.is_some() {
            if let (Some(va), Some(vb)) = (out_a.take(), out_b.take()) {
                return Poll::Ready((va, vb));
            }
        }
        Poll::Pending
    })
    .await
}

async fn try_join2<A, B, T1, T2, E>(a: A, b: B) -> Result<(T1, T2), E>
where
    A: Future<Output = Result<T1, E>>,
    B: Future<Output = Result<T2, E>>,
{
    let mut a = pin!(a);
    let mut b = pin!(b);
    let mut out_a = None;
    let mut out_b = None;
    std::future::poll_fn(|cx| {
        if out_a.is_none() {
            match a.as_mut().poll(cx) {
                Poll::Ready(Ok(v)) => out_a = Some(v),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {}
            }
        }
        if out_b.is_none() {
            match b.as_mut().poll(cx) {
                Poll::Ready(Ok(v)) => out_b = Some(v),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => {}
            }
        }
        if out_a.is_some() && out_b.is_some() {
            if let (Some(va), Some(vb)) = (out_a.take(), out_b.take()) {
                return Poll::Ready(Ok((va, vb)));
            }
        }
        Poll::Pending
    })
    .await
}

/// Tracks DEC private mode 2026 (`\x1b[?2026h` .. `\x1b[?2026l`) synchronized
/// output framing and alternate-screen mode (`?1049h/l`, `?1047h/l`, `?47h/l`)
/// across arbitrary `%output` chunk boundaries.
#[derive(Clone, Copy, Debug, Default)]
struct SyncOutputTracker {
    in_sync: bool,
    in_alt_screen: bool,
    tail: [u8; 7],
    tail_len: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SyncObservation {
    in_sync: bool,
    ended_sync: bool,
}

impl SyncOutputTracker {
    fn reset_sync(&mut self) {
        self.in_sync = false;
        self.tail_len = 0;
    }

    fn set_alt_screen(&mut self, alt: bool) {
        self.in_alt_screen = alt;
    }

    fn in_alt_screen(&self) -> bool {
        self.in_alt_screen
    }

    fn apply_dec_private(
        window: &[u8],
        in_sync: &mut bool,
        ended_sync: &mut bool,
        in_alt_screen: &mut bool,
    ) -> usize {
        if window.len() >= 8 {
            match &window[..8] {
                SYNC_OUTPUT_START => {
                    *in_sync = true;
                    return 8;
                }
                SYNC_OUTPUT_END => {
                    *in_sync = false;
                    *ended_sync = true;
                    return 8;
                }
                b"\x1b[?1049h" | b"\x1b[?1047h" => {
                    *in_alt_screen = true;
                    return 8;
                }
                b"\x1b[?1049l" | b"\x1b[?1047l" => {
                    *in_alt_screen = false;
                    return 8;
                }
                _ => {}
            }
        }
        if window.len() >= 6 {
            match &window[..6] {
                b"\x1b[?47h" => {
                    *in_alt_screen = true;
                    return 6;
                }
                b"\x1b[?47l" => {
                    *in_alt_screen = false;
                    return 6;
                }
                _ => {}
            }
        }
        0
    }

    fn observe(&mut self, bytes: &[u8]) -> SyncObservation {
        let mut ended_sync = false;
        if bytes.is_empty() {
            return SyncObservation {
                in_sync: self.in_sync,
                ended_sync,
            };
        }
        // Check boundary-spanning match starting strictly inside carried tail
        // and crossing into `bytes` (avoids double-counting interior sequences).
        let prefix_len = bytes.len().min(self.tail.len());
        if self.tail_len > 0 {
            let mut bridge = [0_u8; 14];
            let total = self.tail_len + prefix_len;
            bridge[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            bridge[self.tail_len..total].copy_from_slice(&bytes[..prefix_len]);
            let mut idx = 0;
            while idx < self.tail_len {
                if bridge[idx] == 0x1b
                    && idx + 2 < total
                    && bridge[idx + 1] == b'['
                    && bridge[idx + 2] == b'?'
                {
                    let matched = Self::apply_dec_private(
                        &bridge[idx..total],
                        &mut self.in_sync,
                        &mut ended_sync,
                        &mut self.in_alt_screen,
                    );
                    if matched > 0 && idx + matched > self.tail_len {
                        idx += matched;
                        continue;
                    }
                }
                idx += 1;
            }
        }
        // Scan interior of `bytes` directly without extra allocation.
        if bytes.len() >= 6 {
            let mut idx = 0;
            while idx + 6 <= bytes.len() {
                if bytes[idx] == 0x1b && bytes[idx + 1] == b'[' && bytes[idx + 2] == b'?' {
                    let matched = Self::apply_dec_private(
                        &bytes[idx..],
                        &mut self.in_sync,
                        &mut ended_sync,
                        &mut self.in_alt_screen,
                    );
                    if matched > 0 {
                        idx += matched;
                        continue;
                    }
                }
                idx += 1;
            }
        }
        // Retain up to 7 trailing bytes for next chunk boundary.
        let keep = bytes.len().min(self.tail.len());
        if bytes.len() >= self.tail.len() {
            self.tail[..keep].copy_from_slice(&bytes[bytes.len() - keep..]);
            self.tail_len = keep;
        } else {
            let combined = self.tail_len + bytes.len();
            if combined <= self.tail.len() {
                self.tail[self.tail_len..combined].copy_from_slice(bytes);
                self.tail_len = combined;
            } else {
                let shift = combined - self.tail.len();
                self.tail.copy_within(shift..self.tail_len, 0);
                let kept_old = self.tail_len - shift;
                self.tail[kept_old..kept_old + bytes.len()].copy_from_slice(bytes);
                self.tail_len = self.tail.len();
            }
        }
        SyncObservation {
            in_sync: self.in_sync,
            ended_sync,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutputPaceAction {
    FlushNow,
    DeferUntil(Time),
}

fn decide_output_pace(
    now: Time,
    buffered_bytes: usize,
    obs: SyncObservation,
    has_deferred_non_output: bool,
    next_pace_time: Time,
    existing_deadline: Option<Time>,
) -> OutputPaceAction {
    if buffered_bytes >= BURST_FLUSH_THRESHOLD_BYTES
        || (!obs.in_sync && now >= next_pace_time)
        || has_deferred_non_output
    {
        return OutputPaceAction::FlushNow;
    }
    if obs.in_sync {
        let max_hold_nanos = u64::try_from(SYNC_OUTPUT_MAX_HOLD.as_nanos()).unwrap_or(u64::MAX);
        let sync_cap = now.saturating_add_nanos(max_hold_nanos);
        let deadline = match existing_deadline {
            Some(existing) if existing > now => existing.min(sync_cap),
            _ => sync_cap,
        };
        OutputPaceAction::DeferUntil(deadline)
    } else {
        OutputPaceAction::DeferUntil(next_pace_time)
    }
}

fn advance_pace_time(now: Time) -> Time {
    now.saturating_add_nanos(u64::try_from(OUTPUT_COALESCE_WINDOW.as_nanos()).unwrap_or(u64::MAX))
}

#[derive(Clone)]
pub(crate) struct StreamPane {
    pub pane_id: String,
    pub journal_id: String,
    pub tmux_target: String,
    pub tmux_pane_id: Option<String>,
}

#[derive(Debug)]
pub(crate) enum StreamError {
    Backpressure,
    ClientProtocol(&'static str),
    ControlClosed,
    ControlProtocol(&'static str),
    Io(std::io::Error),
    Recording(std::io::Error),
    Json(serde_json::Error),
    SessionUnavailable,
    Terminal(TerminalError),
    Timeout(&'static str),
    Tmux(String),
}

impl fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backpressure => formatter.write_str("terminal viewer fell behind"),
            Self::ClientProtocol(detail) => write!(formatter, "invalid terminal client: {detail}"),
            Self::ControlClosed => formatter.write_str("tmux control connection closed"),
            Self::ControlProtocol(detail) => {
                write!(formatter, "tmux control protocol failed: {detail}")
            }
            Self::Recording(error) => {
                write!(
                    formatter,
                    "terminal recording failed; output paused: {error}"
                )
            }
            Self::Io(error) => write!(formatter, "terminal stream I/O failed: {error}"),
            Self::Json(error) => write!(formatter, "terminal stream JSON failed: {error}"),
            Self::SessionUnavailable => {
                formatter.write_str("terminal authentication is no longer valid")
            }
            Self::Terminal(error) => error.fmt(formatter),
            Self::Timeout(operation) => {
                write!(formatter, "terminal stream timed out during {operation}")
            }
            Self::Tmux(detail) => write!(formatter, "tmux stream command failed: {detail}"),
        }
    }
}

impl Error for StreamError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) | Self::Recording(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Terminal(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for StreamError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for StreamError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<TerminalError> for StreamError {
    fn from(value: TerminalError) -> Self {
        Self::Terminal(value)
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum ClientEvent {
    Hello {
        cols: u16,
        rows: u16,
        #[serde(default)]
        warm: bool,
        #[serde(default)]
        flow: bool,
    },
    Flow {
        bytes: usize,
    },
    Focus,
    Pause,
    Resume,
    Ping,
    Resize {
        cols: u16,
        rows: u16,
    },
    Resync {
        cols: u16,
        rows: u16,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InputKind {
    Raw,
    MouseWheel,
    MouseMotion,
    ApplicationScroll,
}

impl InputKind {
    fn domain(self) -> &'static [u8] {
        match self {
            Self::Raw => b"websocket-raw",
            Self::MouseWheel => b"websocket-wheel",
            Self::MouseMotion => b"websocket-motion",
            Self::ApplicationScroll => b"websocket-application-scroll",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct TerminalGeometry {
    cols: u16,
    rows: u16,
}

impl TerminalGeometry {
    fn new(cols: u16, rows: u16) -> Result<Self, StreamError> {
        validate_geometry(cols, rows)?;
        Ok(Self { cols, rows })
    }
}

struct ReplaySnapshot {
    geometry: TerminalGeometry,
    alternate: bool,
    bytes: Vec<u8>,
}

enum PendingControlOp {
    Pause {
        rx: oneshot::Receiver<Result<Vec<ControlReply>, StreamError>>,
        deadline: Time,
    },
    Repaint {
        barrier: u64,
        barrier_seen: bool,
        rx: oneshot::Receiver<Result<Vec<ControlReply>, StreamError>>,
        deadline: Time,
    },
}

async fn drain_pending_control_op(
    cx: &Cx,
    pending: &mut Option<PendingControlOp>,
) -> Result<(), StreamError> {
    let Some(op) = pending.take() else {
        return Ok(());
    };
    let (mut rx, deadline, label) = match op {
        PendingControlOp::Pause { rx, deadline } => (rx, deadline, "tmux control pause"),
        PendingControlOp::Repaint { rx, deadline, .. } => (rx, deadline, "tmux visible repaint"),
    };
    match select2_biased(rx.recv(cx), sleep_until(deadline)).await {
        Select2::First(Ok(Ok(_))) => Ok(()),
        Select2::First(Ok(Err(error))) => Err(error),
        Select2::First(Err(_)) => Err(StreamError::ControlClosed),
        Select2::Second(()) => Err(StreamError::Timeout(label)),
    }
}

enum ControlNotification {
    Output(Vec<u8>),
    LayoutChanged,
    /// Queued when the first reply block of an atomic replay begins. Output
    /// queued before it is already contained in that replay's capture.
    ReplayBarrier(u64),
}

#[derive(Serialize)]
struct ResetEvent {
    r#type: &'static str,
    geometry: TerminalGeometry,
}

#[derive(Serialize)]
struct ReadyEvent<'a> {
    r#type: &'static str,
    control: &'a TerminalControlView,
    geometry: TerminalGeometry,
    terminal_asset_version: &'static str,
}

#[derive(Serialize)]
struct ControlEvent<'a> {
    r#type: &'static str,
    control: &'a TerminalControlView,
    focused: bool,
}

#[derive(Serialize)]
struct ResyncedEvent<'a> {
    r#type: &'static str,
    control: &'a TerminalControlView,
    geometry: TerminalGeometry,
}

#[derive(Serialize)]
struct AckEvent<'a> {
    r#type: &'static str,
    sequence: u64,
    control: &'a TerminalControlView,
    duplicate: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    history_preserved: bool,
}

#[derive(Serialize)]
struct ErrorEvent<'a> {
    r#type: &'static str,
    code: &'a str,
    message: &'a str,
    recoverable: bool,
}

#[derive(Serialize)]
struct PongEvent {
    r#type: &'static str,
}

trait WsSink {
    fn send_msg<'a>(
        &'a mut self,
        cx: &'a Cx,
        message: Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), StreamError>> + Send + 'a>>;
}

impl WsSink for ServerWebSocket<TcpStream> {
    fn send_msg<'a>(
        &'a mut self,
        cx: &'a Cx,
        message: Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), StreamError>> + Send + 'a>> {
        Box::pin(async move {
            self.send(cx, message)
                .await
                .map_err(|_| StreamError::ControlClosed)
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_terminal_socket(
    cx: Cx,
    mut socket: ServerWebSocket<TcpStream>,
    runtime: RuntimeHandle,
    terminal: Arc<TerminalService>,
    pane: StreamPane,
    actor: String,
    auth: Arc<HttpAuth>,
    context: SessionContext,
) {
    if let Err(error) = run_terminal_socket_inner(
        &cx,
        &mut socket,
        runtime,
        terminal,
        pane,
        actor,
        auth,
        context,
    )
    .await
    {
        if matches!(error, StreamError::Backpressure) {
            return;
        }
        let message = error.to_string();
        let event = ErrorEvent {
            r#type: "error",
            code: error_code(&error),
            message: message.as_str(),
            recoverable: !matches!(
                error,
                StreamError::ClientProtocol(_) | StreamError::SessionUnavailable
            ),
        };
        if matches!(error, StreamError::SessionUnavailable) {
            if let Ok(text) = serde_json::to_string(&event) {
                let _ = timeout(
                    wall_now(),
                    REVOKED_CLOSE_TIMEOUT,
                    socket.send(&cx, Message::Text(text)),
                )
                .await;
            }
            let _ = timeout(
                wall_now(),
                REVOKED_CLOSE_TIMEOUT,
                socket.close(&cx, CloseReason::normal()),
            )
            .await;
            return;
        }
        let _result = send_json(&cx, &mut socket, &event).await;
    }
    let _result = timeout(
        wall_now(),
        WEBSOCKET_SEND_TIMEOUT,
        socket.close(&cx, CloseReason::normal()),
    )
    .await;
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_terminal_socket_inner(
    cx: &Cx,
    socket: &mut ServerWebSocket<TcpStream>,
    runtime: RuntimeHandle,
    terminal: Arc<TerminalService>,
    pane: StreamPane,
    actor: String,
    auth: Arc<HttpAuth>,
    context: SessionContext,
) -> Result<(), StreamError> {
    validate_termdeck_id(pane.pane_id.as_str())?;
    validate_tmux_target(pane.tmux_target.as_str())?;
    require_stream_session(&auth, &context).await?;
    let ((mut viewport_geometry, is_warm, flow_enabled), mut control) = try_join2(
        receive_hello(cx, socket),
        TmuxControl::spawn(
            cx,
            runtime,
            terminal.tmux_executable(),
            pane.tmux_target.clone(),
            pane.tmux_pane_id.clone(),
            terminal.command_timeout(),
        ),
    )
    .await?;
    // Background warm connections stay passive viewers until explicit focus or input.
    let mut control_view = if is_warm {
        terminal
            .status(pane.pane_id.as_str(), actor.as_str(), unix_ms())
            .await?
    } else {
        match terminal
            .acquire(pane.pane_id.as_str(), actor.as_str(), unix_ms(), false)
            .await
        {
            Ok(value) => value,
            Err(_error) => {
                terminal
                    .status(pane.pane_id.as_str(), actor.as_str(), unix_ms())
                    .await?
            }
        }
    };
    let root = terminal.output_journal_root.clone().ok_or_else(|| {
        StreamError::Recording(std::io::Error::other("recording root unavailable"))
    })?;
    // Skip redundant latest-view journal writes when warm-connected or when a
    // verified primary pipe-pane recorder is already capturing this pane.
    let mut journal = if !is_warm && !pipe_sink_alive(root.clone(), pane.journal_id.clone()).await {
        Some(AsyncJournal::spawn(root.clone(), pane.journal_id.clone()))
    } else {
        None
    };
    // `TmuxControl::spawn` attaches with `CONTROL_FLAGS_VIEWER`; only an active
    // controller needs an explicit mode switch before initial replay.
    let mut writer_active = !is_warm && control_view.mine;
    if !is_warm {
        control.ensure_input_control(cx).await;
    }
    if writer_active {
        control.set_writer_mode(cx, true, viewport_geometry).await?;
    }
    // Output resumes inside the replay transaction; anything tmux emits while
    // the replay is sent stays queued (byte-bounded) and follows it in order.
    let replay = control.initial_replay(cx).await?;
    let mut geometry = replay.geometry;
    if let Some(active_journal) = journal.as_ref() {
        active_journal
            .enqueue(&replay.bytes, Some((geometry.cols, geometry.rows)))
            .map_err(StreamError::Recording)?;
    }
    require_stream_session(&auth, &context).await?;
    send_json(
        cx,
        socket,
        &ResetEvent {
            r#type: "reset",
            geometry,
        },
    )
    .await?;
    send_message(cx, socket, Message::Binary(Bytes::from(replay.bytes))).await?;
    send_json(
        cx,
        socket,
        &ReadyEvent {
            r#type: "ready",
            control: &control_view,
            geometry,
            terminal_asset_version: "termdeck-xterm-v2",
        },
    )
    .await?;

    let mut pending_client_messages: VecDeque<Result<Option<Message>, ()>> = VecDeque::new();
    let mut output_buf: Vec<u8> = Vec::with_capacity(OUTPUT_BUFFER_INITIAL_CAPACITY);
    let mut sync_tracker = SyncOutputTracker::default();
    sync_tracker.set_alt_screen(replay.alternate);
    let mut output_flush_deadline: Option<Time> = None;
    let mut next_pace_time: Time = wall_now();
    let mut interactive_echo_until: Option<Instant> = None;
    let mut output_paused = false;
    let mut in_flight_output_bytes: usize = 0;
    let mut output_window_bytes: usize = FLOW_INITIAL_WINDOW_BYTES;
    let mut flow_collapsed = false;
    let mut oldest_unacked_at: Option<Instant> = None;
    let mut pending_control_op: Option<PendingControlOp> = None;
    if is_warm {
        control.pause_output(cx).await?;
        output_paused = true;
    }

    let mut heartbeat = interval(wall_now(), HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let _ = heartbeat.tick_async(cx).await;
    let mut session_check = interval(wall_now(), SESSION_CHECK_INTERVAL);
    session_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let _ = session_check.tick_async(cx).await;

    loop {
        let repaint_barrier_seen = matches!(
            pending_control_op,
            Some(PendingControlOp::Repaint {
                barrier_seen: true,
                ..
            })
        );
        let client_fut = async {
            if let Some(buffered) = pending_client_messages.pop_front() {
                buffered
            } else {
                socket.recv(cx).await.map_err(|_| ())
            }
        };
        let control_op_fut = async {
            match pending_control_op.as_mut() {
                Some(PendingControlOp::Pause { rx, deadline }) => {
                    let limit = *deadline;
                    match select2_biased(rx.recv(cx), sleep_until(limit)).await {
                        Select2::First(res) => Ok(res),
                        Select2::Second(()) => Err(StreamError::Timeout("tmux control pause")),
                    }
                }
                Some(PendingControlOp::Repaint { rx, deadline, .. }) => {
                    let limit = *deadline;
                    match select2_biased(rx.recv(cx), sleep_until(limit)).await {
                        Select2::First(res) => Ok(res),
                        Select2::Second(()) => Err(StreamError::Timeout("tmux visible repaint")),
                    }
                }
                None => std::future::pending().await,
            }
        };
        let flush_fut = async {
            if let Some(deadline) = output_flush_deadline {
                sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let notification_fut = async {
            if repaint_barrier_seen {
                std::future::pending::<Option<ControlNotification>>().await
            } else {
                control.notification(cx).await
            }
        };
        // Prioritize client keystrokes/control frames ahead of non-blocking
        // control ops and pane output bursts so typing stays sub-millisecond.
        let event = select6_biased(
            client_fut,
            control_op_fut,
            flush_fut,
            notification_fut,
            heartbeat.tick_async(cx),
            session_check.tick_async(cx),
        )
        .await;

        match event {
            Select6::First(message) => {
                let message = message.map_err(|()| StreamError::ControlClosed)?;
                let Some(message) = message else {
                    break;
                };
                // Recheck before input, focus/takeover, resize or any reply.
                // The periodic branch separately closes an idle/output-only
                // socket. SQLite work stays off the terminal executor thread.
                require_stream_session(&auth, &context).await?;
                match message {
                    Message::Binary(frame) => {
                        let (sequence, bytes, kind) = parse_input_frame(frame.as_ref())?;
                        // Passive mouse input must never take a pane from another
                        // controller, including when the browser's lease view
                        // is stale. authorize_input checks the current lease.
                        if kind == InputKind::Raw && (!control_view.mine || !writer_active) {
                            control.ensure_input_control(cx).await;
                            if journal.is_none()
                                && !pipe_sink_alive(root.clone(), pane.journal_id.clone()).await
                            {
                                journal = Some(AsyncJournal::spawn(
                                    root.clone(),
                                    pane.journal_id.clone(),
                                ));
                            }
                            control_view = terminal
                                .acquire(pane.pane_id.as_str(), actor.as_str(), unix_ms(), true)
                                .await?;
                            writer_active = control_view.mine;
                            control
                                .set_writer_mode(cx, writer_active, viewport_geometry)
                                .await?;
                            send_sink_json(
                                cx,
                                socket,
                                &ControlEvent {
                                    r#type: "control",
                                    control: &control_view,
                                    focused: false,
                                },
                            )
                            .await?;
                        }
                        if kind == InputKind::Raw && output_paused {
                            drain_pending_control_op(cx, &mut pending_control_op).await?;
                            output_paused = false;
                            flow_collapsed = false;
                            in_flight_output_bytes = 0;
                            output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                            oldest_unacked_at = None;
                            output_buf.clear();
                            output_flush_deadline = None;
                            sync_tracker.reset_sync();
                            let (resynced_geometry, resynced_alt) = send_sink_resync(
                                cx,
                                socket,
                                &mut control,
                                &control_view,
                                viewport_geometry,
                                journal.as_ref(),
                                &auth,
                                &context,
                            )
                            .await?;
                            geometry = resynced_geometry;
                            sync_tracker.set_alt_screen(resynced_alt);
                        }
                        // Coalesce back-to-back MouseMotion hover frames to the latest
                        // coordinate while preserving strict causal barriers before any
                        // click/keystroke/wheel/text frame AND emitting ordered acks.
                        if kind == InputKind::MouseMotion {
                            let mut motion_frames = Vec::with_capacity(8);
                            let mut tail_messages = Vec::with_capacity(8);
                            motion_frames.push((sequence, bytes.to_vec()));
                            let mut last_seq = sequence;
                            while motion_frames.len() < 64 {
                                let next_item =
                                    if let Some(buffered) = pending_client_messages.pop_front() {
                                        Some(buffered)
                                    } else {
                                        try_recv_ready(cx, socket).await
                                    };
                                let Some(next_result) = next_item else {
                                    break;
                                };
                                match next_result {
                                    Ok(Some(Message::Binary(next_bin))) => {
                                        if let Ok((next_seq, next_bytes, InputKind::MouseMotion)) =
                                            parse_input_frame(next_bin.as_ref())
                                            && last_seq.checked_add(1) == Some(next_seq)
                                        {
                                            motion_frames.push((next_seq, next_bytes.to_vec()));
                                            tail_messages.push(next_bin);
                                            last_seq = next_seq;
                                        } else {
                                            pending_client_messages
                                                .push_front(Ok(Some(Message::Binary(next_bin))));
                                            break;
                                        }
                                    }
                                    other => {
                                        pending_client_messages.push_front(other);
                                        break;
                                    }
                                }
                            }
                            if motion_frames.len() > 1 {
                                if let Some(batch_permit) = terminal
                                    .authorize_raw_batch(
                                        pane.pane_id.as_str(),
                                        actor.as_str(),
                                        &motion_frames,
                                        InputKind::MouseMotion.domain(),
                                        unix_ms(),
                                    )
                                    .await?
                                {
                                    let latest = motion_frames
                                        .last()
                                        .map_or(bytes, |(_, payload)| payload.as_slice());
                                    match control.send_input(cx, latest).await {
                                        Ok(()) => {
                                            control_view = terminal
                                                .complete_raw_batch(
                                                    batch_permit,
                                                    InputOutcome::Committed,
                                                    unix_ms(),
                                                )
                                                .await?;
                                            send_batch_acks(
                                                cx,
                                                socket,
                                                &motion_frames,
                                                &control_view,
                                            )
                                            .await?;
                                            continue;
                                        }
                                        Err(error) => {
                                            let _result = terminal
                                                .complete_raw_batch(
                                                    batch_permit,
                                                    InputOutcome::Indeterminate,
                                                    unix_ms(),
                                                )
                                                .await;
                                            return Err(error);
                                        }
                                    }
                                } else {
                                    for tail_bin in tail_messages.into_iter().rev() {
                                        pending_client_messages
                                            .push_front(Ok(Some(Message::Binary(tail_bin))));
                                    }
                                }
                            }
                        }
                        // Keep a standalone Ctrl+L distinct from adjacent keystrokes.
                        // Never interpret form feeds inside a paste as shortcuts.
                        if kind == InputKind::Raw
                            && bytes != CTRL_L
                            && bytes.len() <= INPUT_CHUNK_BYTES
                        {
                            let mut raw_frames = Vec::with_capacity(8);
                            let mut raw_messages = Vec::with_capacity(8);
                            let mut coalesced = Vec::with_capacity(bytes.len().max(64));
                            raw_frames.push((sequence, bytes.to_vec()));
                            coalesced.extend_from_slice(bytes);
                            let mut last_seq = sequence;
                            while raw_frames.len() < 64 && pending_client_messages.is_empty() {
                                let Some(next_result) = try_recv_ready(cx, socket).await else {
                                    break;
                                };
                                match next_result {
                                    Ok(Some(Message::Binary(next_bin))) => {
                                        if let Ok((next_seq, next_bytes, InputKind::Raw)) =
                                            parse_input_frame(next_bin.as_ref())
                                            && next_bytes != CTRL_L
                                            && last_seq.checked_add(1) == Some(next_seq)
                                            && coalesced.len().saturating_add(next_bytes.len())
                                                <= INPUT_CHUNK_BYTES
                                        {
                                            raw_frames.push((next_seq, next_bytes.to_vec()));
                                            coalesced.extend_from_slice(next_bytes);
                                            raw_messages.push(next_bin);
                                            last_seq = next_seq;
                                        } else {
                                            pending_client_messages
                                                .push_back(Ok(Some(Message::Binary(next_bin))));
                                            break;
                                        }
                                    }
                                    other => {
                                        pending_client_messages.push_back(other);
                                        break;
                                    }
                                }
                            }
                            if raw_frames.len() > 1 {
                                if let Some(batch_permit) = terminal
                                    .authorize_raw_batch(
                                        pane.pane_id.as_str(),
                                        actor.as_str(),
                                        &raw_frames,
                                        InputKind::Raw.domain(),
                                        unix_ms(),
                                    )
                                    .await?
                                {
                                    match control.send_input(cx, &coalesced).await {
                                        Ok(()) => {
                                            control_view = terminal
                                                .complete_raw_batch(
                                                    batch_permit,
                                                    InputOutcome::Committed,
                                                    unix_ms(),
                                                )
                                                .await?;
                                            send_batch_acks(cx, socket, &raw_frames, &control_view)
                                                .await?;
                                            interactive_echo_until =
                                                Some(Instant::now() + INTERACTIVE_ECHO_BOOST);
                                            next_pace_time = wall_now();
                                            if !output_buf.is_empty()
                                                && !flow_collapsed
                                                && !output_paused
                                                && (!flow_enabled
                                                    || in_flight_output_bytes < output_window_bytes)
                                            {
                                                output_flush_deadline = None;
                                                let sent = flush_output_buffer(
                                                    cx,
                                                    socket,
                                                    &mut output_buf,
                                                    journal.as_ref(),
                                                    &auth,
                                                    &context,
                                                )
                                                .await?;
                                                if flow_enabled && sent > 0 {
                                                    if in_flight_output_bytes == 0 {
                                                        oldest_unacked_at = Some(Instant::now());
                                                    }
                                                    in_flight_output_bytes =
                                                        in_flight_output_bytes.saturating_add(sent);
                                                }
                                            } else if flow_enabled
                                                && flow_collapsed
                                                && !output_paused
                                                && pending_control_op.is_none()
                                                && in_flight_output_bytes <= output_window_bytes
                                            {
                                                let (barrier, rx) =
                                                    control.begin_fast_visible_repaint(cx).await?;
                                                pending_control_op =
                                                    Some(PendingControlOp::Repaint {
                                                        barrier,
                                                        barrier_seen: false,
                                                        rx,
                                                        deadline: control
                                                            .command_timeout_deadline(),
                                                    });
                                            }
                                            continue;
                                        }
                                        Err(error) => {
                                            let _result = terminal
                                                .complete_raw_batch(
                                                    batch_permit,
                                                    InputOutcome::Indeterminate,
                                                    unix_ms(),
                                                )
                                                .await;
                                            return Err(error);
                                        }
                                    }
                                } else {
                                    for tail_bin in raw_messages.into_iter().rev() {
                                        pending_client_messages
                                            .push_front(Ok(Some(Message::Binary(tail_bin))));
                                    }
                                }
                            }
                        }
                        let decision = terminal
                            .authorize_input(
                                pane.pane_id.as_str(),
                                actor.as_str(),
                                sequence,
                                kind.domain(),
                                bytes,
                                unix_ms(),
                            )
                            .await?;
                        match decision {
                            InputDecision::Duplicate(view) => {
                                control_view = view;
                                send_sink_json(
                                    cx,
                                    socket,
                                    &AckEvent {
                                        r#type: "ack",
                                        sequence,
                                        control: &control_view,
                                        duplicate: true,
                                        history_preserved: false,
                                    },
                                )
                                .await?;
                            }
                            InputDecision::Execute(permit) => {
                                let delivered = match kind {
                                    InputKind::Raw if bytes == CTRL_L => {
                                        control.handle_ctrl_l(cx).await
                                    }
                                    InputKind::Raw | InputKind::MouseMotion => {
                                        control.send_input(cx, bytes).await.map(|()| false)
                                    }
                                    InputKind::MouseWheel => {
                                        control.send_mouse_wheel(cx, bytes).await.map(|()| false)
                                    }
                                    InputKind::ApplicationScroll => control
                                        .send_application_scroll(cx, bytes)
                                        .await
                                        .map(|()| false),
                                };
                                match delivered {
                                    Ok(history_preserved) => {
                                        control_view = terminal
                                            .complete_input(
                                                permit,
                                                InputOutcome::Committed,
                                                unix_ms(),
                                            )
                                            .await?;
                                        send_sink_json(
                                            cx,
                                            socket,
                                            &AckEvent {
                                                r#type: "ack",
                                                sequence,
                                                control: &control_view,
                                                duplicate: false,
                                                history_preserved,
                                            },
                                        )
                                        .await?;
                                        if kind == InputKind::Raw {
                                            interactive_echo_until =
                                                Some(Instant::now() + INTERACTIVE_ECHO_BOOST);
                                            next_pace_time = wall_now();
                                            if !output_buf.is_empty()
                                                && !flow_collapsed
                                                && !output_paused
                                                && (!flow_enabled
                                                    || in_flight_output_bytes < output_window_bytes)
                                            {
                                                output_flush_deadline = None;
                                                let sent = flush_output_buffer(
                                                    cx,
                                                    socket,
                                                    &mut output_buf,
                                                    journal.as_ref(),
                                                    &auth,
                                                    &context,
                                                )
                                                .await?;
                                                if flow_enabled && sent > 0 {
                                                    if in_flight_output_bytes == 0 {
                                                        oldest_unacked_at = Some(Instant::now());
                                                    }
                                                    in_flight_output_bytes =
                                                        in_flight_output_bytes.saturating_add(sent);
                                                }
                                            } else if flow_enabled
                                                && flow_collapsed
                                                && !output_paused
                                                && pending_control_op.is_none()
                                                && in_flight_output_bytes <= output_window_bytes
                                            {
                                                let (barrier, rx) =
                                                    control.begin_fast_visible_repaint(cx).await?;
                                                pending_control_op =
                                                    Some(PendingControlOp::Repaint {
                                                        barrier,
                                                        barrier_seen: false,
                                                        rx,
                                                        deadline: control
                                                            .command_timeout_deadline(),
                                                    });
                                            }
                                        }
                                    }
                                    Err(error) => {
                                        let _result = terminal
                                            .complete_input(
                                                permit,
                                                InputOutcome::Indeterminate,
                                                unix_ms(),
                                            )
                                            .await;
                                        return Err(error);
                                    }
                                }
                            }
                        }
                    }
                    Message::Text(text) => {
                        if text.len() > MAX_CLIENT_TEXT_BYTES {
                            return Err(StreamError::ClientProtocol("text frame is too large"));
                        }
                        match serde_json::from_str::<ClientEvent>(text.as_str())? {
                            ClientEvent::Hello { .. } => {
                                return Err(StreamError::ClientProtocol(
                                    "hello may only be sent once",
                                ));
                            }
                            ClientEvent::Flow { bytes } => {
                                if flow_enabled {
                                    if let Some(started) = oldest_unacked_at
                                        && (bytes >= 4 * 1024
                                            || in_flight_output_bytes >= FLOW_MIN_WINDOW_BYTES)
                                    {
                                        output_window_bytes = adjust_flow_window(
                                            output_window_bytes,
                                            started.elapsed().as_millis(),
                                        );
                                    }
                                    in_flight_output_bytes =
                                        in_flight_output_bytes.saturating_sub(bytes);
                                    if in_flight_output_bytes == 0 {
                                        oldest_unacked_at = None;
                                    } else if bytes > 0 {
                                        oldest_unacked_at = Some(Instant::now());
                                    }
                                    if flow_collapsed
                                        && !output_paused
                                        && pending_control_op.is_none()
                                        && in_flight_output_bytes <= output_window_bytes / 2
                                    {
                                        let (barrier, rx) =
                                            control.begin_fast_visible_repaint(cx).await?;
                                        pending_control_op = Some(PendingControlOp::Repaint {
                                            barrier,
                                            barrier_seen: false,
                                            rx,
                                            deadline: control.command_timeout_deadline(),
                                        });
                                    } else if !flow_collapsed
                                        && !output_paused
                                        && !output_buf.is_empty()
                                        && in_flight_output_bytes < output_window_bytes
                                    {
                                        output_flush_deadline = None;
                                        let sent = flush_output_buffer(
                                            cx,
                                            socket,
                                            &mut output_buf,
                                            journal.as_ref(),
                                            &auth,
                                            &context,
                                        )
                                        .await?;
                                        if sent > 0 {
                                            if in_flight_output_bytes == 0 {
                                                oldest_unacked_at = Some(Instant::now());
                                            }
                                            in_flight_output_bytes =
                                                in_flight_output_bytes.saturating_add(sent);
                                        }
                                        next_pace_time = advance_pace_time(wall_now());
                                    }
                                }
                            }
                            ClientEvent::Pause => {
                                drain_pending_control_op(cx, &mut pending_control_op).await?;
                                if !output_buf.is_empty() {
                                    let sent = flush_output_buffer(
                                        cx,
                                        socket,
                                        &mut output_buf,
                                        journal.as_ref(),
                                        &auth,
                                        &context,
                                    )
                                    .await?;
                                    if flow_enabled && sent > 0 {
                                        if in_flight_output_bytes == 0 {
                                            oldest_unacked_at = Some(Instant::now());
                                        }
                                        in_flight_output_bytes =
                                            in_flight_output_bytes.saturating_add(sent);
                                    }
                                }
                                output_flush_deadline = None;
                                if !output_paused && !flow_collapsed {
                                    control.pause_output(cx).await?;
                                }
                                output_paused = true;
                                flow_collapsed = false;
                            }
                            ClientEvent::Resume => {
                                drain_pending_control_op(cx, &mut pending_control_op).await?;
                                control.ensure_input_control(cx).await;
                                if output_paused || flow_collapsed {
                                    output_paused = false;
                                    flow_collapsed = false;
                                    in_flight_output_bytes = 0;
                                    output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                                    oldest_unacked_at = None;
                                    output_buf.clear();
                                    output_flush_deadline = None;
                                    sync_tracker.reset_sync();
                                    let (resynced_geometry, resynced_alt) = send_sink_resync(
                                        cx,
                                        socket,
                                        &mut control,
                                        &control_view,
                                        viewport_geometry,
                                        journal.as_ref(),
                                        &auth,
                                        &context,
                                    )
                                    .await?;
                                    geometry = resynced_geometry;
                                    sync_tracker.set_alt_screen(resynced_alt);
                                }
                            }
                            ClientEvent::Focus => {
                                drain_pending_control_op(cx, &mut pending_control_op).await?;
                                control.ensure_input_control(cx).await;
                                // The cached view can predate HTTP management or
                                // another stream. Focus must check current ownership.
                                if journal.is_none()
                                    && !pipe_sink_alive(root.clone(), pane.journal_id.clone()).await
                                {
                                    journal = Some(AsyncJournal::spawn(
                                        root.clone(),
                                        pane.journal_id.clone(),
                                    ));
                                }
                                control_view =
                                    focus_pane_control(&terminal, &pane, actor.clone()).await?;
                                writer_active = control_view.mine;
                                control
                                    .set_writer_mode(cx, writer_active, viewport_geometry)
                                    .await?;
                                send_sink_json(
                                    cx,
                                    socket,
                                    &ControlEvent {
                                        r#type: "control",
                                        control: &control_view,
                                        focused: true,
                                    },
                                )
                                .await?;
                                if output_paused || flow_collapsed {
                                    output_paused = false;
                                    flow_collapsed = false;
                                    in_flight_output_bytes = 0;
                                    output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                                    oldest_unacked_at = None;
                                    output_buf.clear();
                                    output_flush_deadline = None;
                                    sync_tracker.reset_sync();
                                    let (resynced_geometry, resynced_alt) = send_sink_resync(
                                        cx,
                                        socket,
                                        &mut control,
                                        &control_view,
                                        viewport_geometry,
                                        journal.as_ref(),
                                        &auth,
                                        &context,
                                    )
                                    .await?;
                                    geometry = resynced_geometry;
                                    sync_tracker.set_alt_screen(resynced_alt);
                                }
                            }
                            ClientEvent::Resize { cols, rows } => {
                                drain_pending_control_op(cx, &mut pending_control_op).await?;
                                viewport_geometry = TerminalGeometry::new(cols, rows)?;
                                if control_view.mine {
                                    control_view = terminal
                                        .status(pane.pane_id.as_str(), actor.as_str(), unix_ms())
                                        .await?;
                                    writer_active = control_view.mine;
                                    if !control_view.mine {
                                        control
                                            .set_writer_mode(cx, false, viewport_geometry)
                                            .await?;
                                        send_sink_json(
                                            cx,
                                            socket,
                                            &ControlEvent {
                                                r#type: "control",
                                                control: &control_view,
                                                focused: false,
                                            },
                                        )
                                        .await?;
                                        if flow_collapsed && !output_paused {
                                            output_buf.clear();
                                            output_flush_deadline = None;
                                            sync_tracker.reset_sync();
                                            flow_collapsed = false;
                                            in_flight_output_bytes = 0;
                                            output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                                            oldest_unacked_at = None;
                                            let (resynced_geometry, resynced_alt) =
                                                send_sink_resync(
                                                    cx,
                                                    socket,
                                                    &mut control,
                                                    &control_view,
                                                    viewport_geometry,
                                                    journal.as_ref(),
                                                    &auth,
                                                    &context,
                                                )
                                                .await?;
                                            geometry = resynced_geometry;
                                            sync_tracker.set_alt_screen(resynced_alt);
                                        }
                                        continue;
                                    }
                                    control.set_writer_mode(cx, true, viewport_geometry).await?;
                                    let observed = control.current_geometry(cx).await?;
                                    if observed != geometry || flow_collapsed {
                                        output_buf.clear();
                                        output_flush_deadline = None;
                                        sync_tracker.reset_sync();
                                        output_paused = false;
                                        flow_collapsed = false;
                                        in_flight_output_bytes = 0;
                                        output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                                        oldest_unacked_at = None;
                                        let (resynced_geometry, resynced_alt) = send_sink_resync(
                                            cx,
                                            socket,
                                            &mut control,
                                            &control_view,
                                            viewport_geometry,
                                            journal.as_ref(),
                                            &auth,
                                            &context,
                                        )
                                        .await?;
                                        geometry = resynced_geometry;
                                        sync_tracker.set_alt_screen(resynced_alt);
                                    } else {
                                        send_sink_json(
                                            cx,
                                            socket,
                                            &ResyncedEvent {
                                                r#type: "resynced",
                                                control: &control_view,
                                                geometry,
                                            },
                                        )
                                        .await?;
                                    }
                                }
                            }
                            ClientEvent::Resync { cols, rows } => {
                                drain_pending_control_op(cx, &mut pending_control_op).await?;
                                viewport_geometry = TerminalGeometry::new(cols, rows)?;
                                output_buf.clear();
                                output_flush_deadline = None;
                                sync_tracker.reset_sync();
                                output_paused = false;
                                flow_collapsed = false;
                                in_flight_output_bytes = 0;
                                output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                                oldest_unacked_at = None;
                                let (resynced_geometry, resynced_alt) = send_sink_resync(
                                    cx,
                                    socket,
                                    &mut control,
                                    &control_view,
                                    viewport_geometry,
                                    journal.as_ref(),
                                    &auth,
                                    &context,
                                )
                                .await?;
                                geometry = resynced_geometry;
                                sync_tracker.set_alt_screen(resynced_alt);
                            }
                            ClientEvent::Ping => {
                                send_sink_json(cx, socket, &PongEvent { r#type: "pong" }).await?;
                            }
                        }
                    }
                    Message::Ping(value) => {
                        send_sink_message(cx, socket, Message::Pong(value)).await?;
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => break,
                }
            }
            Select6::Second(op_result) => {
                let completed = pending_control_op.take();
                let replies = op_result?.map_err(|_| StreamError::ControlClosed)??;
                match completed {
                    Some(PendingControlOp::Pause { .. }) => {
                        let interactive_boost =
                            interactive_echo_until.is_some_and(|until| Instant::now() < until);
                        let ready_to_repaint = flow_enabled
                            && flow_collapsed
                            && !output_paused
                            && (in_flight_output_bytes <= output_window_bytes / 2
                                || (interactive_boost
                                    && in_flight_output_bytes <= output_window_bytes));
                        if ready_to_repaint {
                            let (barrier, rx) = control.begin_fast_visible_repaint(cx).await?;
                            pending_control_op = Some(PendingControlOp::Repaint {
                                barrier,
                                barrier_seen: false,
                                rx,
                                deadline: control.command_timeout_deadline(),
                            });
                        }
                    }
                    Some(PendingControlOp::Repaint {
                        barrier,
                        barrier_seen,
                        ..
                    }) => {
                        flow_collapsed = false;
                        output_buf.clear();
                        output_flush_deadline = None;
                        sync_tracker.reset_sync();
                        if let Some(repaint) = control.finish_fast_visible_repaint(
                            barrier,
                            barrier_seen,
                            replies,
                            geometry,
                        )? {
                            let sent = send_output_slice(
                                cx,
                                socket,
                                repaint.as_slice(),
                                journal.as_ref(),
                                &auth,
                                &context,
                            )
                            .await?;
                            if sent > 0 {
                                if in_flight_output_bytes == 0 {
                                    oldest_unacked_at = Some(Instant::now());
                                }
                                in_flight_output_bytes =
                                    in_flight_output_bytes.saturating_add(sent);
                            }
                            next_pace_time = advance_pace_time(wall_now());
                        } else {
                            in_flight_output_bytes = 0;
                            output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                            oldest_unacked_at = None;
                            let (resynced_geometry, resynced_alt) = send_sink_resync(
                                cx,
                                socket,
                                &mut control,
                                &control_view,
                                viewport_geometry,
                                journal.as_ref(),
                                &auth,
                                &context,
                            )
                            .await?;
                            geometry = resynced_geometry;
                            sync_tracker.set_alt_screen(resynced_alt);
                            next_pace_time = advance_pace_time(wall_now());
                        }
                    }
                    None => {}
                }
            }
            Select6::Third(()) => {
                output_flush_deadline = None;
                if !output_buf.is_empty()
                    && (!flow_enabled
                        || in_flight_output_bytes < output_window_bytes
                        || oldest_unacked_at
                            .is_some_and(|sent| sent.elapsed() >= FLOW_STALL_TIMEOUT))
                {
                    if flow_enabled
                        && in_flight_output_bytes >= output_window_bytes
                        && oldest_unacked_at
                            .is_some_and(|sent| sent.elapsed() >= FLOW_STALL_TIMEOUT)
                    {
                        in_flight_output_bytes = 0;
                        oldest_unacked_at = None;
                    }
                    let sent = flush_output_buffer(
                        cx,
                        socket,
                        &mut output_buf,
                        journal.as_ref(),
                        &auth,
                        &context,
                    )
                    .await?;
                    if flow_enabled && sent > 0 {
                        if in_flight_output_bytes == 0 {
                            oldest_unacked_at = Some(Instant::now());
                        }
                        in_flight_output_bytes = in_flight_output_bytes.saturating_add(sent);
                    }
                    next_pace_time = advance_pace_time(wall_now());
                }
            }
            Select6::Fourth(notification) => {
                let Some(notification) = notification else {
                    return Err(StreamError::ControlClosed);
                };
                match notification {
                    ControlNotification::Output(output) => {
                        if flow_collapsed || output_paused {
                            continue;
                        }
                        if flow_enabled
                            && in_flight_output_bytes >= output_window_bytes
                            && oldest_unacked_at
                                .is_some_and(|sent| sent.elapsed() >= FLOW_STALL_TIMEOUT)
                        {
                            in_flight_output_bytes = 0;
                            oldest_unacked_at = None;
                        }
                        let start = output_buf.len();
                        output_buf.extend_from_slice(&output);
                        let collapse_limit = if sync_tracker.in_alt_screen() {
                            FLOW_ALT_COLLAPSE_BYTES
                        } else {
                            FLOW_NORMAL_COLLAPSE_BYTES
                        };
                        let max_coalesce = if !flow_enabled {
                            MAX_OUTPUT_FRAME_BYTES
                        } else if in_flight_output_bytes >= output_window_bytes {
                            collapse_limit
                        } else {
                            output_window_bytes.max(24 * 1024)
                        };
                        control.coalesce_output_into(&mut output_buf, max_coalesce);
                        let obs = sync_tracker.observe(&output_buf[start..]);
                        if flow_enabled && in_flight_output_bytes >= output_window_bytes {
                            let collapse_limit = if sync_tracker.in_alt_screen() {
                                FLOW_ALT_COLLAPSE_BYTES
                            } else {
                                FLOW_NORMAL_COLLAPSE_BYTES
                            };
                            if output_buf.len() >= collapse_limit && pending_control_op.is_none() {
                                flow_collapsed = true;
                                output_buf.clear();
                                output_flush_deadline = None;
                                sync_tracker.reset_sync();
                                let rx = control.begin_pause_output(cx).await?;
                                pending_control_op = Some(PendingControlOp::Pause {
                                    rx,
                                    deadline: control.command_timeout_deadline(),
                                });
                            } else {
                                output_flush_deadline = None;
                            }
                            continue;
                        }
                        let now = wall_now();
                        let interactive_boost =
                            interactive_echo_until.is_some_and(|until| Instant::now() < until);
                        let effective_pace = if interactive_boost {
                            now
                        } else {
                            next_pace_time
                        };
                        match decide_output_pace(
                            now,
                            output_buf.len(),
                            obs,
                            control.has_deferred_non_output(),
                            effective_pace,
                            output_flush_deadline,
                        ) {
                            OutputPaceAction::FlushNow => {
                                output_flush_deadline = None;
                                let sent = flush_output_buffer(
                                    cx,
                                    socket,
                                    &mut output_buf,
                                    journal.as_ref(),
                                    &auth,
                                    &context,
                                )
                                .await?;
                                if flow_enabled && sent > 0 {
                                    if in_flight_output_bytes == 0 {
                                        oldest_unacked_at = Some(Instant::now());
                                    }
                                    in_flight_output_bytes =
                                        in_flight_output_bytes.saturating_add(sent);
                                }
                                next_pace_time = advance_pace_time(wall_now());
                            }
                            OutputPaceAction::DeferUntil(deadline) => {
                                output_flush_deadline = Some(deadline);
                            }
                        }
                    }
                    ControlNotification::ReplayBarrier(observed) => {
                        if let Some(PendingControlOp::Repaint {
                            barrier,
                            barrier_seen,
                            ..
                        }) = pending_control_op.as_mut()
                            && *barrier == observed
                        {
                            *barrier_seen = true;
                        }
                    }
                    ControlNotification::LayoutChanged => {
                        drain_pending_control_op(cx, &mut pending_control_op).await?;
                        if !output_buf.is_empty() {
                            output_flush_deadline = None;
                            let sent = flush_output_buffer(
                                cx,
                                socket,
                                &mut output_buf,
                                journal.as_ref(),
                                &auth,
                                &context,
                            )
                            .await?;
                            if flow_enabled && sent > 0 {
                                if in_flight_output_bytes == 0 {
                                    oldest_unacked_at = Some(Instant::now());
                                }
                                in_flight_output_bytes =
                                    in_flight_output_bytes.saturating_add(sent);
                            }
                        }
                        let was_mine = control_view.mine;
                        if was_mine {
                            control_view = terminal
                                .status(pane.pane_id.as_str(), actor.as_str(), unix_ms())
                                .await?;
                            writer_active = control_view.mine;
                        }
                        let observed = control.current_geometry(cx).await?;
                        if observed != geometry || (flow_collapsed && !output_paused) {
                            output_buf.clear();
                            output_flush_deadline = None;
                            sync_tracker.reset_sync();
                            output_paused = false;
                            flow_collapsed = false;
                            in_flight_output_bytes = 0;
                            output_window_bytes = FLOW_INITIAL_WINDOW_BYTES;
                            oldest_unacked_at = None;
                            let (resynced_geometry, resynced_alt) = send_sink_resync(
                                cx,
                                socket,
                                &mut control,
                                &control_view,
                                viewport_geometry,
                                journal.as_ref(),
                                &auth,
                                &context,
                            )
                            .await?;
                            geometry = resynced_geometry;
                            sync_tracker.set_alt_screen(resynced_alt);
                        } else if was_mine && !control_view.mine {
                            control
                                .set_writer_mode(cx, false, viewport_geometry)
                                .await?;
                            send_sink_json_authed(
                                cx,
                                socket,
                                &ControlEvent {
                                    r#type: "control",
                                    control: &control_view,
                                    focused: false,
                                },
                                &auth,
                                &context,
                            )
                            .await?;
                        }
                    }
                }
            }
            Select6::Fifth(_) => {
                if control_view.mine {
                    control_view = match terminal
                        .heartbeat(pane.pane_id.as_str(), actor.as_str(), unix_ms())
                        .await
                    {
                        Ok(value) => value,
                        Err(_error) => {
                            terminal
                                .status(pane.pane_id.as_str(), actor.as_str(), unix_ms())
                                .await?
                        }
                    };
                    if !control_view.mine && writer_active {
                        writer_active = false;
                        control
                            .set_writer_mode(cx, false, viewport_geometry)
                            .await?;
                    }
                    send_sink_json_authed(
                        cx,
                        socket,
                        &ControlEvent {
                            r#type: "control",
                            control: &control_view,
                            focused: false,
                        },
                        &auth,
                        &context,
                    )
                    .await?;
                }
            }
            Select6::Sixth(_) => {
                require_stream_session(&auth, &context).await?;
                match decide_flow_stall_action(FlowStallState {
                    flow_enabled,
                    flow_collapsed,
                    output_paused,
                    has_pending_control_op: pending_control_op.is_some(),
                    has_buffered_output: !output_buf.is_empty(),
                    in_flight_output_bytes,
                    output_window_bytes,
                    oldest_unacked_elapsed: oldest_unacked_at.map(|sent| sent.elapsed()),
                }) {
                    FlowStallAction::None => {}
                    FlowStallAction::RepaintCollapsed => {
                        in_flight_output_bytes = 0;
                        oldest_unacked_at = None;
                        let (barrier, rx) = control.begin_fast_visible_repaint(cx).await?;
                        pending_control_op = Some(PendingControlOp::Repaint {
                            barrier,
                            barrier_seen: false,
                            rx,
                            deadline: control.command_timeout_deadline(),
                        });
                    }
                    FlowStallAction::FlushStalledBuffer => {
                        in_flight_output_bytes = 0;
                        oldest_unacked_at = None;
                        output_flush_deadline = None;
                        let sent = flush_output_buffer(
                            cx,
                            socket,
                            &mut output_buf,
                            journal.as_ref(),
                            &auth,
                            &context,
                        )
                        .await?;
                        if sent > 0 {
                            oldest_unacked_at = Some(Instant::now());
                            in_flight_output_bytes = sent;
                        }
                        next_pace_time = advance_pace_time(wall_now());
                    }
                }
            }
        }
    }
    if let Some(mut active_journal) = journal.take() {
        let _ = join2(control.shutdown(), active_journal.finish()).await;
    } else {
        control.shutdown().await;
    }
    Ok(())
}

#[rustfmt::skip]
async fn focus_pane_control(
    terminal: &TerminalService,
    pane: &StreamPane,
    actor: String,
) -> Result<TerminalControlView, StreamError> {
    Ok(terminal.focus(pane.pane_id.as_str(), actor.as_str(), unix_ms()).await?)
}

fn adjust_flow_window(current: usize, ack_elapsed_ms: u128) -> usize {
    if ack_elapsed_ms > FLOW_TARGET_ACK_MS {
        (current / 2).max(FLOW_MIN_WINDOW_BYTES)
    } else if ack_elapsed_ms <= FLOW_TARGET_ACK_MS / 2 {
        current.saturating_add(16 * 1024).min(FLOW_MAX_WINDOW_BYTES)
    } else {
        current
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FlowStallAction {
    None,
    RepaintCollapsed,
    FlushStalledBuffer,
}

struct FlowStallState {
    flow_enabled: bool,
    flow_collapsed: bool,
    output_paused: bool,
    has_pending_control_op: bool,
    has_buffered_output: bool,
    in_flight_output_bytes: usize,
    output_window_bytes: usize,
    oldest_unacked_elapsed: Option<Duration>,
}

fn decide_flow_stall_action(state: FlowStallState) -> FlowStallAction {
    if !state.flow_enabled || state.output_paused {
        return FlowStallAction::None;
    }
    let stalled = state
        .oldest_unacked_elapsed
        .is_none_or(|elapsed| elapsed >= FLOW_STALL_TIMEOUT);
    if state.flow_collapsed && !state.has_pending_control_op && stalled {
        return FlowStallAction::RepaintCollapsed;
    }
    if !state.flow_collapsed
        && state.has_buffered_output
        && state.in_flight_output_bytes >= state.output_window_bytes
        && stalled
    {
        return FlowStallAction::FlushStalledBuffer;
    }
    FlowStallAction::None
}

async fn send_output_slice<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    bytes: &[u8],
    journal: Option<&AsyncJournal>,
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<usize, StreamError> {
    if bytes.is_empty() {
        return Ok(0);
    }
    if let Some(active_journal) = journal {
        active_journal
            .enqueue(bytes, None)
            .map_err(StreamError::Recording)?;
    }
    require_stream_session(auth, context).await?;
    let len = bytes.len();
    send_sink_message_authed(
        cx,
        sink,
        Message::Binary(Bytes::copy_from_slice(bytes)),
        auth,
        context,
    )
    .await?;
    Ok(len)
}

async fn flush_output_buffer<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    output_buf: &mut Vec<u8>,
    journal: Option<&AsyncJournal>,
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<usize, StreamError> {
    if output_buf.is_empty() {
        return Ok(0);
    }
    if let Some(active_journal) = journal {
        active_journal
            .enqueue(output_buf.as_slice(), None)
            .map_err(StreamError::Recording)?;
    }
    require_stream_session(auth, context).await?;
    let len = output_buf.len();
    let frame = Bytes::copy_from_slice(output_buf.as_slice());
    output_buf.clear();
    if output_buf.capacity() > MAX_OUTPUT_FRAME_BYTES {
        output_buf.shrink_to(OUTPUT_BUFFER_INITIAL_CAPACITY);
    }
    send_sink_message_authed(cx, sink, Message::Binary(frame), auth, context).await?;
    Ok(len)
}

async fn send_batch_acks<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    frames: &[(u64, Vec<u8>)],
    control_view: &TerminalControlView,
) -> Result<(), StreamError> {
    timeout(wall_now(), WEBSOCKET_SEND_TIMEOUT, async {
        for (ack_seq, _) in frames {
            let mut ack_view = control_view.clone();
            ack_view.next_sequence = control_view
                .next_sequence
                .map(|_| ack_seq.saturating_add(1));
            let text = serde_json::to_string(&AckEvent {
                r#type: "ack",
                sequence: *ack_seq,
                control: &ack_view,
                duplicate: false,
                history_preserved: false,
            })
            .map_err(StreamError::Json)?;
            sink.send_msg(cx, Message::Text(text)).await?;
        }
        Ok::<(), StreamError>(())
    })
    .await
    .map_err(|_| StreamError::Backpressure)?
}

async fn require_stream_session(
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<(), StreamError> {
    if let Some(result) = auth.try_require_session_fast(context, unix_ms()) {
        return result.map_err(|_| StreamError::SessionUnavailable);
    }
    let auth = Arc::clone(auth);
    let context = context.clone();
    spawn_blocking(move || auth.require_session(&context, unix_ms()))
        .await
        .map_err(|_| StreamError::SessionUnavailable)
}

#[allow(clippy::too_many_arguments)]
async fn send_sink_resync<S: WsSink>(
    cx: &Cx,
    sender: &mut S,
    control: &mut TmuxControl,
    control_view: &TerminalControlView,
    viewport_geometry: TerminalGeometry,
    journal: Option<&AsyncJournal>,
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<(TerminalGeometry, bool), StreamError> {
    // Assert the writer grid before capturing so the replay is taken at the
    // size the browser will display; resizing after the capture would force a
    // second layout-change resync.
    control
        .set_writer_mode(cx, control_view.mine, viewport_geometry)
        .await?;
    let replay = control.initial_replay(cx).await?;
    let geometry = replay.geometry;
    let alternate = replay.alternate;
    if let Some(active_journal) = journal {
        active_journal
            .enqueue(&replay.bytes, Some((geometry.cols, geometry.rows)))
            .map_err(StreamError::Recording)?;
    }
    require_stream_session(auth, context).await?;
    send_sink_json_authed(
        cx,
        sender,
        &ResetEvent {
            r#type: "reset",
            geometry,
        },
        auth,
        context,
    )
    .await?;
    send_sink_message_authed(
        cx,
        sender,
        Message::Binary(Bytes::from(replay.bytes)),
        auth,
        context,
    )
    .await?;
    send_sink_json_authed(
        cx,
        sender,
        &ResyncedEvent {
            r#type: "resynced",
            control: control_view,
            geometry,
        },
        auth,
        context,
    )
    .await?;
    Ok((geometry, alternate))
}

fn error_code(error: &StreamError) -> &'static str {
    match error {
        StreamError::Recording(_) => "terminal-recording-failed",
        StreamError::SessionUnavailable => "authentication-required",
        StreamError::Backpressure => "viewer-backpressure",
        StreamError::ClientProtocol(_) | StreamError::Json(_) => "invalid-client-message",
        StreamError::ControlClosed | StreamError::ControlProtocol(_) => "terminal-disconnected",
        StreamError::Io(_) | StreamError::Timeout(_) | StreamError::Tmux(_) => {
            "terminal-transport-failed"
        }
        StreamError::Terminal(TerminalError::NotController) => "controller-changed",
        StreamError::Terminal(TerminalError::Indeterminate) => "input-indeterminate",
        StreamError::Terminal(TerminalError::InvalidSequence { .. }) => "input-sequence-mismatch",
        StreamError::Terminal(_) => "terminal-action-failed",
    }
}

async fn receive_hello(
    cx: &Cx,
    socket: &mut ServerWebSocket<TcpStream>,
) -> Result<(TerminalGeometry, bool, bool), StreamError> {
    let message = timeout(wall_now(), HELLO_TIMEOUT, socket.recv(cx))
        .await
        .map_err(|_| StreamError::Timeout("client hello"))?
        .map_err(|_| StreamError::ControlClosed)?
        .ok_or(StreamError::ControlClosed)?;
    let Message::Text(text) = message else {
        return Err(StreamError::ClientProtocol(
            "first frame must be hello JSON",
        ));
    };
    if text.len() > MAX_CLIENT_TEXT_BYTES {
        return Err(StreamError::ClientProtocol("hello is too large"));
    }
    let ClientEvent::Hello {
        cols,
        rows,
        warm,
        flow,
    } = serde_json::from_str(text.as_str())?
    else {
        return Err(StreamError::ClientProtocol(
            "first frame must be hello JSON",
        ));
    };
    Ok((TerminalGeometry::new(cols, rows)?, warm, flow))
}

fn validate_geometry(columns: u16, rows: u16) -> Result<(), StreamError> {
    if !(MIN_COLUMNS..=MAX_COLUMNS).contains(&columns) || !(MIN_ROWS..=MAX_ROWS).contains(&rows) {
        return Err(StreamError::ClientProtocol(
            "terminal geometry is outside bounds",
        ));
    }
    Ok(())
}

fn parse_input_frame(frame: &[u8]) -> Result<(u64, &[u8], InputKind), StreamError> {
    if frame.len() < 10 {
        return Err(StreamError::ClientProtocol("invalid terminal input frame"));
    }
    let mut kind = match frame[0] {
        INPUT_FRAME_TYPE => InputKind::Raw,
        MOUSE_WHEEL_FRAME_TYPE => InputKind::MouseWheel,
        APPLICATION_SCROLL_FRAME_TYPE => InputKind::ApplicationScroll,
        _ => return Err(StreamError::ClientProtocol("invalid terminal input frame")),
    };
    let sequence = u64::from_be_bytes(
        frame[1..9]
            .try_into()
            .map_err(|_| StreamError::ClientProtocol("invalid terminal sequence"))?,
    );
    let bytes = &frame[9..];
    if bytes.is_empty() || bytes.len() > MAX_TERMINAL_INPUT_BYTES {
        return Err(StreamError::ClientProtocol(
            "terminal input size is outside bounds",
        ));
    }
    if kind == InputKind::MouseWheel && !is_mouse_wheel_packet(bytes) {
        return Err(StreamError::ClientProtocol("invalid terminal mouse wheel"));
    }
    if kind == InputKind::ApplicationScroll && application_scroll_key(bytes).is_none() {
        return Err(StreamError::ClientProtocol("invalid application scroll"));
    }
    // Mouse motion is generated while hovering, before a wheel gesture can
    // reach its own handler. Even an older or stale browser must not turn a
    // pure motion batch into an implicit control request. Clicks and mixed
    // keyboard input keep their existing explicit-intent behavior.
    if kind == InputKind::Raw && is_mouse_motion_payload(bytes) {
        kind = InputKind::MouseMotion;
    }
    Ok((sequence, bytes, kind))
}

/// Admit a small batch of identical vertical reports, never keys, mixed
/// encodings/directions/coordinates, or an unbounded pasted mouse stream.
fn is_mouse_wheel_packet(bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_MOUSE_WHEEL_BYTES * MAX_MOUSE_WHEEL_REPORTS {
        return false;
    }
    let Some((button, length)) = mouse_packet(bytes) else {
        return false;
    };
    if !matches!(button & !28, 64 | 65)
        || bytes.len() % length != 0
        || bytes.len() / length > MAX_MOUSE_WHEEL_REPORTS
    {
        return false;
    }
    let packet = &bytes[..length];
    bytes.chunks_exact(length).all(|chunk| chunk == packet)
}

fn is_mouse_motion_payload(mut bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    while !bytes.is_empty() {
        let Some((button, length)) = mouse_packet(bytes) else {
            return false;
        };
        if !matches!(button & !28, 32..=35) {
            return false;
        }
        bytes = &bytes[length..];
    }
    true
}

fn mouse_packet(bytes: &[u8]) -> Option<(u32, usize)> {
    if bytes.starts_with(b"\x1b[M") {
        if bytes.len() >= 6 && bytes[3] >= 32 && bytes[4] >= 33 && bytes[5] >= 33 {
            return Some((u32::from(bytes[3] - 32), 6));
        }
        return None;
    }
    let end = bytes
        .iter()
        .take(MAX_MOUSE_WHEEL_BYTES)
        .position(|byte| *byte == b'M')?;
    let bytes = &bytes[..=end];
    if bytes.len() > MAX_MOUSE_WHEEL_BYTES {
        return None;
    }
    let encoded = bytes
        .strip_prefix(b"\x1b[<")
        .and_then(|value| value.strip_suffix(b"M"))?;
    let mut iter = encoded.split(|byte| *byte == b';');
    let f0 = iter.next()?;
    let f1 = iter.next()?;
    let f2 = iter.next()?;
    if iter.next().is_some() {
        return None;
    }
    for field in [f0, f1, f2] {
        if field.is_empty() || field.len() > 6 || !field.iter().all(u8::is_ascii_digit) {
            return None;
        }
    }
    let button = std::str::from_utf8(f0).ok()?.parse::<u32>().ok()?;
    let _x = std::str::from_utf8(f1).ok()?.parse::<u32>().ok()?;
    let _y = std::str::from_utf8(f2).ok()?.parse::<u32>().ok()?;
    // SGR pixel coordinates are zero based, unlike cell coordinates.
    Some((button, bytes.len()))
}

fn application_scroll_key(bytes: &[u8]) -> Option<(&'static str, usize)> {
    if bytes.is_empty() || bytes.len() > MAX_APPLICATION_SCROLL_PAGES * 4 || bytes.len() % 4 != 0 {
        return None;
    }
    let first = &bytes[..4];
    let key = match first {
        b"\x1b[5~" => "PageUp",
        b"\x1b[6~" => "PageDown",
        _ => return None,
    };
    bytes
        .chunks_exact(4)
        .all(|chunk| chunk == first)
        .then_some((key, bytes.len() / 4))
}

fn application_scroll_command(pane_id: &str, bytes: &[u8]) -> Result<String, StreamError> {
    validate_tmux_pane_id(pane_id)?;
    let (key, count) = application_scroll_key(bytes)
        .ok_or(StreamError::ClientProtocol("invalid application scroll"))?;
    // Evaluate mode inside tmux's command queue. A stale browser gesture must
    // not become shell/prompt input after the application exits or enables
    // its mouse protocol. Navigation never implicitly acquires control.
    Ok(format!(
        "if-shell -F -t {pane_id} '#{{&&:#{{alternate_on}},#{{!:{MOUSE_REPORTING_FORMAT}}}}}' 'send-keys -N {count} -t {pane_id} {key}'"
    ))
}

fn mouse_wheel_command(pane_id: &str, bytes: &[u8]) -> Result<String, StreamError> {
    validate_tmux_pane_id(pane_id)?;
    if !is_mouse_wheel_packet(bytes) {
        return Err(StreamError::ClientProtocol("invalid terminal mouse wheel"));
    }
    let mut input = format!("send-keys -t {pane_id} -H");
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut input, " {byte:02x}")
            .map_err(|_| StreamError::ControlProtocol("input encoding failed"))?;
    }
    // Check the application's mouse mode inside tmux's command queue. A mode
    // change after browser rendering therefore cannot leak a wheel report to
    // a shell or a prompt that has stopped accepting mouse events.
    let sgr = u8::from(bytes.starts_with(b"\x1b[<"));
    let format = format!("#{{&&:{MOUSE_REPORTING_FORMAT},#{{==:#{{mouse_sgr_flag}},{sgr}}}}}");
    Ok(format!("if-shell -F -t {pane_id} '{format}' '{input}'"))
}

async fn send_json<S: WsSink>(
    cx: &Cx,
    socket: &mut S,
    value: &impl Serialize,
) -> Result<(), StreamError> {
    let text = serde_json::to_string(value)?;
    send_message(cx, socket, Message::Text(text)).await
}

async fn send_message<S: WsSink>(
    cx: &Cx,
    socket: &mut S,
    message: Message,
) -> Result<(), StreamError> {
    timeout(
        wall_now(),
        WEBSOCKET_SEND_TIMEOUT,
        socket.send_msg(cx, message),
    )
    .await
    .map_err(|_| StreamError::Backpressure)?
}

async fn send_sink_json<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    value: &impl Serialize,
) -> Result<(), StreamError> {
    let text = serde_json::to_string(value)?;
    send_sink_message(cx, sink, Message::Text(text)).await
}

async fn send_sink_message<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    message: Message,
) -> Result<(), StreamError> {
    timeout(
        wall_now(),
        WEBSOCKET_SEND_TIMEOUT,
        sink.send_msg(cx, message),
    )
    .await
    .map_err(|_| StreamError::Backpressure)?
}

async fn send_sink_json_authed<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    value: &impl Serialize,
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<(), StreamError> {
    let text = serde_json::to_string(value)?;
    send_sink_message_authed(cx, sink, Message::Text(text), auth, context).await
}

async fn send_sink_message_authed<S: WsSink>(
    cx: &Cx,
    sink: &mut S,
    message: Message,
    auth: &Arc<HttpAuth>,
    context: &SessionContext,
) -> Result<(), StreamError> {
    send_sink_message_checked(cx, sink, message, || require_stream_session(auth, context)).await
}

async fn send_sink_message_checked<S, F, Fut>(
    cx: &Cx,
    sink: &mut S,
    message: Message,
    check_session: F,
) -> Result<(), StreamError>
where
    S: WsSink,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), StreamError>>,
{
    send_sink_message_with_intervals(
        cx,
        sink,
        message,
        WEBSOCKET_SEND_TIMEOUT,
        SESSION_CHECK_INTERVAL,
        check_session,
    )
    .await
}

async fn send_sink_message_with_intervals<S, F, Fut>(
    cx: &Cx,
    sink: &mut S,
    message: Message,
    send_timeout: Duration,
    check_interval: Duration,
    mut check_session: F,
) -> Result<(), StreamError>
where
    S: WsSink,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), StreamError>>,
{
    let mut send_fut = pin!(sink.send_msg(cx, message));
    if let Some(result) = std::future::poll_fn(|task_cx| match send_fut.as_mut().poll(task_cx) {
        Poll::Ready(res) => Poll::Ready(Some(res)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
    {
        return result;
    }
    let mut send_deadline = pin!(sleep(wall_now(), send_timeout));
    let mut session_check = interval(wall_now(), check_interval);
    session_check.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // Consume the initial immediate tick; subsequent ticks fire every check_interval while blocked.
    let _ = session_check.tick_async(cx).await;
    loop {
        match select3_biased(
            session_check.tick_async(cx),
            send_deadline.as_mut(),
            send_fut.as_mut(),
        )
        .await
        {
            Select3::First(_) => {
                check_session().await?;
            }
            Select3::Second(()) => {
                return Err(StreamError::Backpressure);
            }
            Select3::Third(result) => {
                return result;
            }
        }
    }
}

struct InputControl {
    request_tx: mpsc::Sender<CommandRequest>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    actor: JoinHandle<()>,
    command_timeout: Duration,
}

impl InputControl {
    async fn spawn(
        cx: &Cx,
        runtime: RuntimeHandle,
        tmux_executable: Arc<PathBuf>,
        target: String,
        pane_id: String,
        command_timeout: Duration,
    ) -> Result<Self, StreamError> {
        let mut command = crate::tmux_runtime::command(tmux_executable.as_ref()).await?;
        command
            .arg(CONTROL_MODE_ARGUMENT)
            .arg("attach-session")
            .arg("-f")
            .arg(CONTROL_FLAGS_INPUT)
            .arg("-t")
            .arg(target.as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(process_stream_error)?;
        let stdin = child
            .stdin()
            .ok_or(StreamError::ControlProtocol("tmux input stdin unavailable"))?;
        let stdout = child.stdout().ok_or(StreamError::ControlProtocol(
            "tmux input stdout unavailable",
        ))?;
        let (request_tx, request_rx) = mpsc::channel(CONTROL_REQUEST_CAPACITY);
        let (output_tx, _output_rx) = mpsc::unbounded_channel();
        let output = OutputQueue {
            tx: output_tx,
            pending_bytes: Arc::new(AtomicUsize::new(0)),
        };
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (ready_tx, mut ready_rx) = oneshot::channel();
        let actor_cx = cx.clone();
        let actor = runtime.spawn(async move {
            let _result = control_actor(ControlActorContext {
                cx: actor_cx,
                child,
                stdin,
                stdout,
                request_rx,
                output,
                shutdown_rx,
                ready_tx,
                pane_id,
                ignore_notifications: true,
            })
            .await;
        });
        timeout(wall_now(), command_timeout, ready_rx.recv(cx))
            .await
            .map_err(|_| StreamError::Timeout("tmux input control greeting"))?
            .map_err(|_| StreamError::ControlClosed)??;
        Ok(Self {
            request_tx,
            shutdown_tx: Some(shutdown_tx),
            actor,
            command_timeout,
        })
    }

    async fn command(&self, cx: &Cx, command: String) -> Result<ControlReply, StreamError> {
        if command.is_empty()
            || command.len() > MAX_CONTROL_COMMAND_BYTES
            || command.contains(['\n', '\r', '\0'])
        {
            return Err(StreamError::ControlProtocol("invalid control command"));
        }
        let (reply_tx, mut reply_rx) = oneshot::channel();
        self.request_tx
            .send(
                cx,
                CommandRequest {
                    command,
                    blocks: 1,
                    barrier: None,
                    reply: reply_tx,
                },
            )
            .await
            .map_err(|_| StreamError::ControlClosed)?;
        let mut replies = timeout(wall_now(), self.command_timeout, reply_rx.recv(cx))
            .await
            .map_err(|_| StreamError::Timeout("tmux input control command"))?
            .map_err(|_| StreamError::ControlClosed)??;
        replies
            .pop()
            .ok_or(StreamError::ControlProtocol("tmux reply was empty"))
    }

    async fn shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown_tx.take() {
            let _result = shutdown.send_blocking(());
        }
        let _result = timeout(wall_now(), Duration::from_secs(2), &mut self.actor).await;
    }
}

struct TmuxControl {
    request_tx: mpsc::Sender<CommandRequest>,
    output_rx: mpsc::UnboundedReceiver<ControlNotification>,
    pending_output: Arc<AtomicUsize>,
    deferred: Option<ControlNotification>,
    next_barrier: u64,
    shutdown_tx: Option<oneshot::Sender<()>>,
    actor: JoinHandle<()>,
    input_spawn_ctx: Option<(RuntimeHandle, Arc<PathBuf>)>,
    input_spawn_attempts: u8,
    input_control: Option<InputControl>,
    command_timeout: Duration,
    pane_id: String,
    target: String,
}

type ReplySender = oneshot::Sender<Result<Vec<ControlReply>, StreamError>>;

struct CommandRequest {
    command: String,
    /// Number of `%begin` reply blocks: one per command in a `;` list.
    blocks: usize,
    barrier: Option<u64>,
    reply: ReplySender,
}

struct ControlReply {
    lines: Vec<Vec<u8>>,
}

struct PendingReply {
    reply: ReplySender,
    remaining: usize,
    barrier: Option<u64>,
    replies: Vec<ControlReply>,
}

struct ActiveBlock {
    identity: [Vec<u8>; 3],
    owned: bool,
    lines: Vec<Vec<u8>>,
    bytes: usize,
    greeting: bool,
}

/// Actor-side viewer output queue with an explicit byte bound.
struct OutputQueue {
    tx: mpsc::UnboundedSender<ControlNotification>,
    pending_bytes: Arc<AtomicUsize>,
}

impl OutputQueue {
    fn push(&self, notification: ControlNotification) -> Result<(), StreamError> {
        let cost = notification_cost(&notification);
        let queued = self
            .pending_bytes
            .fetch_add(cost, Ordering::AcqRel)
            .saturating_add(cost);
        if queued > MAX_PENDING_OUTPUT_BYTES {
            return Err(StreamError::Backpressure);
        }
        self.tx
            .send(notification)
            .map_err(|_| StreamError::ControlClosed)
    }
}

fn notification_cost(notification: &ControlNotification) -> usize {
    match notification {
        ControlNotification::Output(bytes) => bytes.len().max(NOTIFICATION_COST_BYTES),
        ControlNotification::LayoutChanged | ControlNotification::ReplayBarrier(_) => {
            NOTIFICATION_COST_BYTES
        }
    }
}

impl TmuxControl {
    async fn spawn(
        cx: &Cx,
        runtime: RuntimeHandle,
        tmux_executable: Arc<PathBuf>,
        target: String,
        known_pane_id: Option<String>,
        command_timeout: Duration,
    ) -> Result<Self, StreamError> {
        validate_tmux_target(target.as_str())?;
        let pane_id = match known_pane_id.filter(|id| validate_tmux_pane_id(id.as_str()).is_ok()) {
            Some(id) => id,
            None => {
                resolve_pane_id(
                    cx,
                    tmux_executable.as_ref(),
                    target.as_str(),
                    command_timeout,
                )
                .await?
            }
        };
        let mut command = crate::tmux_runtime::command(tmux_executable.as_ref()).await?;
        command
            .arg(CONTROL_MODE_ARGUMENT)
            .arg("attach-session")
            .arg("-f")
            .arg(CONTROL_FLAGS_VIEWER)
            .arg("-t")
            .arg(target.as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(process_stream_error)?;
        let stdin = child
            .stdin()
            .ok_or(StreamError::ControlProtocol("tmux stdin unavailable"))?;
        let stdout = child
            .stdout()
            .ok_or(StreamError::ControlProtocol("tmux stdout unavailable"))?;
        let (request_tx, request_rx) = mpsc::channel(CONTROL_REQUEST_CAPACITY);
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        let pending_output = Arc::new(AtomicUsize::new(0));
        let output = OutputQueue {
            tx: output_tx,
            pending_bytes: Arc::clone(&pending_output),
        };
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let (ready_tx, mut ready_rx) = oneshot::channel();
        let actor_pane = pane_id.clone();
        let actor_cx = cx.clone();
        let input_spawn_ctx = Some((runtime.clone(), Arc::clone(&tmux_executable)));
        let actor = runtime.spawn(async move {
            let _result = control_actor(ControlActorContext {
                cx: actor_cx,
                child,
                stdin,
                stdout,
                request_rx,
                output,
                shutdown_rx,
                ready_tx,
                pane_id: actor_pane,
                ignore_notifications: false,
            })
            .await;
        });
        timeout(wall_now(), command_timeout, ready_rx.recv(cx))
            .await
            .map_err(|_| StreamError::Timeout("tmux control greeting"))?
            .map_err(|_| StreamError::ControlClosed)??;
        Ok(Self {
            request_tx,
            output_rx,
            pending_output,
            deferred: None,
            next_barrier: 0,
            shutdown_tx: Some(shutdown_tx),
            actor,
            input_spawn_ctx,
            input_spawn_attempts: 0,
            input_control: None,
            command_timeout,
            pane_id,
            target,
        })
    }

    fn command_timeout_deadline(&self) -> Time {
        wall_now().saturating_add_nanos(
            u64::try_from(self.command_timeout.as_nanos()).unwrap_or(u64::MAX),
        )
    }

    async fn ensure_input_control(&mut self, cx: &Cx) {
        if self.input_control.is_some()
            || self.input_spawn_attempts >= MAX_INPUT_CONTROL_SPAWN_ATTEMPTS
        {
            return;
        }
        let Some((runtime, tmux_executable)) = self.input_spawn_ctx.clone() else {
            return;
        };
        self.input_spawn_attempts = self.input_spawn_attempts.saturating_add(1);
        let spawn_timeout = self.command_timeout.min(INPUT_CONTROL_SPAWN_TIMEOUT);
        if let Ok(input) = InputControl::spawn(
            cx,
            runtime,
            tmux_executable,
            self.target.clone(),
            self.pane_id.clone(),
            spawn_timeout,
        )
        .await
        {
            self.input_control = Some(input);
            self.input_spawn_ctx = None;
        }
    }

    fn dequeued(&self, notification: ControlNotification) -> ControlNotification {
        self.pending_output
            .fetch_sub(notification_cost(&notification), Ordering::AcqRel);
        notification
    }

    async fn notification(&mut self, cx: &Cx) -> Option<ControlNotification> {
        if let Some(notification) = self.deferred.take() {
            return Some(notification);
        }
        let notification = self.output_rx.recv(cx).await.ok()?;
        Some(self.dequeued(notification))
    }

    fn try_notification(&mut self) -> Option<ControlNotification> {
        if let Some(notification) = self.deferred.take() {
            return Some(notification);
        }
        let notification = self.output_rx.try_recv().ok()?;
        Some(self.dequeued(notification))
    }

    fn has_deferred_non_output(&self) -> bool {
        matches!(
            self.deferred,
            Some(ControlNotification::LayoutChanged | ControlNotification::ReplayBarrier(_))
        )
    }

    /// Append output that is already queued directly into the reusable buffer,
    /// bounded by `max_bytes` (clamped to `MAX_OUTPUT_FRAME_BYTES`).
    /// The first non-output notification is deferred, preserving order.
    fn coalesce_output_into(&mut self, output: &mut Vec<u8>, max_bytes: usize) {
        let limit = max_bytes.min(MAX_OUTPUT_FRAME_BYTES);
        while output.len() < limit {
            match self.try_notification() {
                Some(ControlNotification::Output(next))
                    if output.len().saturating_add(next.len()) <= limit =>
                {
                    output.extend_from_slice(&next);
                }
                Some(other) => {
                    self.deferred = Some(other);
                    break;
                }
                None => break,
            }
        }
    }

    #[allow(dead_code)]
    fn coalesce_output(&mut self, mut output: Vec<u8>) -> Vec<u8> {
        self.coalesce_output_into(&mut output, MAX_OUTPUT_FRAME_BYTES);
        output
    }

    /// Drop notifications queued before `barrier`; later output is kept.
    fn discard_until_barrier(&mut self, barrier: u64) -> Result<(), StreamError> {
        while let Some(notification) = self.try_notification() {
            if matches!(notification, ControlNotification::ReplayBarrier(value) if value == barrier)
            {
                return Ok(());
            }
        }
        Err(StreamError::ControlProtocol(
            "replay barrier was not observed",
        ))
    }

    async fn command(&self, cx: &Cx, command: String) -> Result<ControlReply, StreamError> {
        self.command_blocks(cx, command, 1, None)
            .await?
            .pop()
            .ok_or(StreamError::ControlProtocol("tmux reply was empty"))
    }

    async fn begin_command_blocks(
        &self,
        cx: &Cx,
        command: String,
        blocks: usize,
        barrier: Option<u64>,
    ) -> Result<oneshot::Receiver<Result<Vec<ControlReply>, StreamError>>, StreamError> {
        if command.is_empty()
            || command.len() > MAX_CONTROL_COMMAND_BYTES
            || command.contains(['\n', '\r', '\0'])
            || !(1..=MAX_COMMAND_BLOCKS).contains(&blocks)
        {
            return Err(StreamError::ControlProtocol("invalid control command"));
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.request_tx
            .send(
                cx,
                CommandRequest {
                    command,
                    blocks,
                    barrier,
                    reply: reply_tx,
                },
            )
            .await
            .map_err(|_| StreamError::ControlClosed)?;
        Ok(reply_rx)
    }

    async fn command_blocks(
        &self,
        cx: &Cx,
        command: String,
        blocks: usize,
        barrier: Option<u64>,
    ) -> Result<Vec<ControlReply>, StreamError> {
        let mut reply_rx = self
            .begin_command_blocks(cx, command, blocks, barrier)
            .await?;
        let replies = timeout(wall_now(), self.command_timeout, reply_rx.recv(cx))
            .await
            .map_err(|_| StreamError::Timeout("tmux control command"))?
            .map_err(|_| StreamError::ControlClosed)??;
        if replies.len() != blocks {
            return Err(StreamError::ControlProtocol(
                "tmux reply block count changed",
            ));
        }
        Ok(replies)
    }

    async fn begin_pause_output(
        &self,
        cx: &Cx,
    ) -> Result<oneshot::Receiver<Result<Vec<ControlReply>, StreamError>>, StreamError> {
        self.begin_command_blocks(
            cx,
            refresh_pane_action(self.pane_id.as_str(), "pause")?,
            1,
            None,
        )
        .await
    }

    async fn pause_output(&self, cx: &Cx) -> Result<(), StreamError> {
        self.command(cx, refresh_pane_action(self.pane_id.as_str(), "pause")?)
            .await?;
        Ok(())
    }

    async fn set_writer_mode(
        &self,
        cx: &Cx,
        writer: bool,
        geometry: TerminalGeometry,
    ) -> Result<(), StreamError> {
        let flags = if writer {
            CONTROL_FLAGS_WRITER
        } else {
            CONTROL_FLAGS_VIEWER
        };
        self.command(
            cx,
            format!(
                "refresh-client -f {flags} -C {}x{}",
                geometry.cols, geometry.rows
            ),
        )
        .await?;
        Ok(())
    }

    async fn input_command(
        &mut self,
        cx: &Cx,
        command: String,
    ) -> Result<ControlReply, StreamError> {
        if let Some(input) = self.input_control.as_ref() {
            match input.command(cx, command.clone()).await {
                Ok(reply) => return Ok(reply),
                Err(StreamError::ControlClosed | StreamError::Io(_) | StreamError::Timeout(_)) => {
                    if let Some(mut dead) = self.input_control.take() {
                        dead.shutdown().await;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        self.command(cx, command).await
    }

    // Fullscreen Codex clears its own conversation on Ctrl+L. The alternate
    // buffer has no browser scrollback from which to recover it. Query the
    // current pane only for this key, after authorization, so switching back
    // to a shell or a different TUI immediately restores normal delivery.
    async fn handle_ctrl_l(&mut self, cx: &Cx) -> Result<bool, StreamError> {
        let reply = self
            .input_command(
                cx,
                format!(
                    "display-message -p -t {} '#{{?alternate_on,#{{pane_pid}},0}}'",
                    self.pane_id
                ),
            )
            .await?;
        let pid = reply
            .lines
            .first()
            .and_then(|line| std::str::from_utf8(line).ok())
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_default();
        if pid != 0 && spawn_blocking(move || foreground_codex(pid)).await {
            return Ok(true);
        }
        self.send_input(cx, CTRL_L).await?;
        Ok(false)
    }

    async fn send_input(&mut self, cx: &Cx, bytes: &[u8]) -> Result<(), StreamError> {
        if bytes.is_empty() || bytes.len() > MAX_TERMINAL_INPUT_BYTES {
            return Err(StreamError::ClientProtocol(
                "terminal input size is outside bounds",
            ));
        }
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            let mut command = format!("send-keys -t {} -H", self.pane_id);
            for byte in chunk {
                use std::fmt::Write as _;
                write!(&mut command, " {byte:02x}")
                    .map_err(|_| StreamError::ControlProtocol("input encoding failed"))?;
            }
            self.input_command(cx, command).await?;
        }
        Ok(())
    }

    async fn send_mouse_wheel(&mut self, cx: &Cx, bytes: &[u8]) -> Result<(), StreamError> {
        self.input_command(cx, mouse_wheel_command(self.pane_id.as_str(), bytes)?)
            .await?;
        Ok(())
    }

    async fn send_application_scroll(&mut self, cx: &Cx, bytes: &[u8]) -> Result<(), StreamError> {
        self.input_command(
            cx,
            application_scroll_command(self.pane_id.as_str(), bytes)?,
        )
        .await?;
        Ok(())
    }

    fn state_command(&self) -> String {
        format!("list-panes -t {} -F '{}'", self.target, PANE_STATE_FORMAT)
    }

    async fn current_state(&self, cx: &Cx) -> Result<PaneState, StreamError> {
        let state_reply = self.command(cx, self.state_command()).await?;
        self.select_state(state_reply.lines.as_slice())
    }

    fn select_state(&self, lines: &[Vec<u8>]) -> Result<PaneState, StreamError> {
        let mut selected = None;
        // list-panes returns every pane in the containing window, even for an
        // explicit adopted pane target. Match the identity pinned at attach.
        for line in lines {
            let state = PaneState::parse(line)?;
            if state.pane_id == self.pane_id && selected.replace(state).is_some() {
                return Err(StreamError::ControlProtocol("duplicate pane identity"));
            }
        }
        selected.ok_or(StreamError::ControlProtocol(
            "pane identity changed during attach",
        ))
    }

    async fn current_geometry(&self, cx: &Cx) -> Result<TerminalGeometry, StreamError> {
        Ok(self.current_state(cx).await?.geometry)
    }

    /// Capture a replay without an output gap.
    ///
    /// tmux runs one control line's command list without reading pane output
    /// in between, so pause, pane state, captures, and continue in a single
    /// line leave no window in which pane bytes are applied after the capture
    /// but before output resumes (those bytes were previously discarded by
    /// the pause). Output queued before the pause is already part of the
    /// capture and is discarded up to the replay barrier.
    async fn initial_replay(&mut self, cx: &Cx) -> Result<ReplaySnapshot, StreamError> {
        let requested_history = initial_replay_history_lines(
            u32::try_from(MAX_INITIAL_REPLAY_HISTORY_LINES).unwrap_or(u32::MAX),
            MAX_COLUMNS,
        );
        self.next_barrier = self.next_barrier.wrapping_add(1);
        let barrier = self.next_barrier;
        let commands = [
            refresh_pane_action(self.pane_id.as_str(), "pause")?,
            self.state_command(),
            format!(
                "capture-pane -epq -t {} -J -S -{} -E -1",
                self.pane_id, requested_history
            ),
            format!("capture-pane -epq -t {} -N", self.pane_id),
            refresh_pane_action(self.pane_id.as_str(), "continue")?,
        ];
        let count = commands.len();
        let mut replies = self
            .command_blocks(cx, commands.join(" ; "), count, Some(barrier))
            .await?;
        self.discard_until_barrier(barrier)?;
        let visible = std::mem::take(&mut replies[count - 2].lines);
        let mut history = std::mem::take(&mut replies[2].lines);
        let state = self.select_state(replies[1].lines.as_slice())?;
        let geometry = state.geometry;
        let history_bound = initial_replay_history_lines(state.history_size, geometry.cols);
        if history.len() > history_bound {
            history.drain(..history.len() - history_bound);
        }
        let bytes = build_replay(&state, geometry.rows, history, visible)?;
        Ok(ReplaySnapshot {
            geometry,
            alternate: state.alternate,
            bytes,
        })
    }

    /// Enqueues a zero-flicker visible-only repaint for alternate-screen TUIs
    /// without blocking the stream task's input/ACK path.
    async fn begin_fast_visible_repaint(
        &mut self,
        cx: &Cx,
    ) -> Result<
        (
            u64,
            oneshot::Receiver<Result<Vec<ControlReply>, StreamError>>,
        ),
        StreamError,
    > {
        self.next_barrier = self.next_barrier.wrapping_add(1);
        let barrier = self.next_barrier;
        let commands = [
            refresh_pane_action(self.pane_id.as_str(), "pause")?,
            self.state_command(),
            format!("capture-pane -epq -t {} -N", self.pane_id),
            refresh_pane_action(self.pane_id.as_str(), "continue")?,
        ];
        let rx = self
            .begin_command_blocks(cx, commands.join(" ; "), commands.len(), Some(barrier))
            .await?;
        Ok((barrier, rx))
    }

    /// Completes a queued `begin_fast_visible_repaint` reply. Returns `None`
    /// when the pane left the alternate screen or changed geometry so the
    /// caller falls back to a full resync.
    fn finish_fast_visible_repaint(
        &mut self,
        barrier: u64,
        barrier_seen: bool,
        mut replies: Vec<ControlReply>,
        expected_geometry: TerminalGeometry,
    ) -> Result<Option<Vec<u8>>, StreamError> {
        if replies.len() != 4 {
            return Err(StreamError::ControlProtocol(
                "tmux reply block count changed",
            ));
        }
        if !barrier_seen {
            self.discard_until_barrier(barrier)?;
        }
        let state = self.select_state(replies[1].lines.as_slice())?;
        if !state.alternate || state.geometry != expected_geometry {
            return Ok(None);
        }
        let visible = std::mem::take(&mut replies[2].lines);
        let bytes = build_visible_repaint(&state, state.geometry.rows, visible)?;
        Ok(Some(bytes))
    }

    async fn shutdown(&mut self) {
        if let Some(mut input) = self.input_control.take() {
            let main_shutdown = async {
                if let Some(shutdown) = self.shutdown_tx.take() {
                    let _result = shutdown.send_blocking(());
                }
                let _result = timeout(wall_now(), Duration::from_secs(2), &mut self.actor).await;
            };
            let _ = join2(main_shutdown, input.shutdown()).await;
            return;
        }
        if let Some(shutdown) = self.shutdown_tx.take() {
            let _result = shutdown.send_blocking(());
        }
        let _result = timeout(wall_now(), Duration::from_secs(2), &mut self.actor).await;
    }
}

fn process_stream_error(error: asupersync::process::ProcessError) -> StreamError {
    StreamError::Io(std::io::Error::other(error.to_string()))
}

async fn resolve_pane_id(
    cx: &Cx,
    tmux_executable: &Path,
    target: &str,
    command_timeout: Duration,
) -> Result<String, StreamError> {
    let mut command = crate::tmux_runtime::command(tmux_executable).await?;
    command
        .arg("display-message")
        .arg("-p")
        .arg("-t")
        .arg(target)
        .arg("#{pane_id}")
        .kill_on_drop(true);
    let output = timeout(wall_now(), command_timeout, command.output_async(cx))
        .await
        .map_err(|_| StreamError::Timeout("pane identity"))?
        .map_err(process_stream_error)?;
    if !output.status.success() {
        return Err(StreamError::Tmux(bounded_lossy(&output.stderr)));
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    validate_tmux_pane_id(value.as_str())?;
    Ok(value)
}

struct ControlActorContext {
    cx: Cx,
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    request_rx: mpsc::Receiver<CommandRequest>,
    output: OutputQueue,
    shutdown_rx: oneshot::Receiver<()>,
    ready_tx: oneshot::Sender<Result<(), StreamError>>,
    pane_id: String,
    ignore_notifications: bool,
}

async fn control_actor(context: ControlActorContext) -> Result<(), StreamError> {
    let ControlActorContext {
        cx,
        mut child,
        mut stdin,
        stdout,
        mut request_rx,
        output,
        mut shutdown_rx,
        ready_tx,
        pane_id,
        ignore_notifications,
    } = context;
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut pending = VecDeque::new();
    let mut active: Option<ActiveBlock> = None;
    let mut greeting_pending = true;
    let mut ready_tx = Some(ready_tx);
    let result = loop {
        // Prioritize shutdown and interactive tmux commands (keystrokes/resize)
        // ahead of draining noisy `%output` floods so typing never stalls.
        match select3_biased(
            shutdown_rx.recv(&cx),
            request_rx.recv(&cx),
            reader.read_until(b'\n', &mut line),
        )
        .await
        {
            Select3::First(_) => break Ok(()),
            Select3::Second(request) => {
                let Ok(request) = request else {
                    break Ok(());
                };
                pending.push_back(PendingReply {
                    reply: request.reply,
                    remaining: request.blocks,
                    barrier: request.barrier,
                    replies: Vec::with_capacity(request.blocks),
                });
                if let Err(error) = stdin.write_all(request.command.as_bytes()).await {
                    let entry = pending.pop_back();
                    if let Some(entry) = entry {
                        let _result = entry.reply.send_blocking(Err(StreamError::Io(error)));
                    }
                    break Err(StreamError::ControlClosed);
                }
                if stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() {
                    break Err(StreamError::ControlClosed);
                }
            }
            Select3::Third(read) => {
                let count = read?;
                if count == 0 {
                    break Err(StreamError::ControlClosed);
                }
                let line_bound = if active.is_some() {
                    MAX_CONTROL_LINE_BYTES
                } else {
                    MAX_CONTROL_NOTIFICATION_LINE_BYTES
                };
                if line.len() > line_bound {
                    break Err(StreamError::ControlProtocol("control line exceeded bound"));
                }
                trim_line_ending(&mut line);
                if let Err(error) = handle_control_line(
                    line.as_slice(),
                    &pane_id,
                    ignore_notifications,
                    &mut greeting_pending,
                    &mut ready_tx,
                    &mut pending,
                    &mut active,
                    &output,
                ) {
                    break Err(error);
                }
                line.clear();
            }
        }
    };
    if let Some(ready) = ready_tx.take() {
        let _result = ready.send_blocking(Err(StreamError::ControlClosed));
    }
    while let Some(entry) = pending.pop_front() {
        let _result = entry.reply.send_blocking(Err(StreamError::ControlClosed));
    }
    let _result = child.kill();
    result
}

#[allow(clippy::too_many_arguments)]
fn handle_control_line(
    line: &[u8],
    pane_id: &str,
    ignore_notifications: bool,
    greeting_pending: &mut bool,
    ready_tx: &mut Option<oneshot::Sender<Result<(), StreamError>>>,
    pending: &mut VecDeque<PendingReply>,
    active: &mut Option<ActiveBlock>,
    output: &OutputQueue,
) -> Result<(), StreamError> {
    if let Some((kind, identity)) = parse_marker(line) {
        match kind {
            Marker::Begin => {
                if active.is_some() {
                    append_body(active, line)?;
                    return Ok(());
                }
                let greeting = *greeting_pending;
                if greeting {
                    *greeting_pending = false;
                }
                // Reply blocks arrive in request order; the oldest pending
                // request owns every block until its command list completes.
                let owner = if greeting { None } else { pending.front_mut() };
                let owned = owner.is_some();
                if let Some(barrier) = owner.and_then(|entry| entry.barrier.take()) {
                    output.push(ControlNotification::ReplayBarrier(barrier))?;
                }
                *active = Some(ActiveBlock {
                    identity,
                    owned,
                    lines: Vec::new(),
                    bytes: 0,
                    greeting,
                });
                return Ok(());
            }
            Marker::End | Marker::Error => {
                let Some(block) = active.as_ref() else {
                    return Ok(());
                };
                if block.identity != identity {
                    append_body(active, line)?;
                    return Ok(());
                }
                let block = active
                    .take()
                    .ok_or(StreamError::ControlProtocol("active block vanished"))?;
                if block.greeting {
                    if let Some(ready) = ready_tx.take() {
                        let _result = ready.send_blocking(Ok(()));
                    }
                } else if block.owned {
                    complete_block(pending, kind, block.lines)?;
                }
                return Ok(());
            }
        }
    }
    if active.is_some() {
        append_body(active, line)?;
        return Ok(());
    }
    if line.starts_with(b"%exit") {
        return Err(StreamError::ControlClosed);
    }
    if ignore_notifications {
        return Ok(());
    }
    if let Some(encoded) = output_payload(line, pane_id.as_bytes())
        .or_else(|| extended_output_payload(line, pane_id.as_bytes()))
    {
        let bytes = decode_tmux_output(encoded);
        if !bytes.is_empty() {
            output.push(ControlNotification::Output(bytes))?;
        }
        return Ok(());
    }
    if line.starts_with(b"%layout-change ") {
        output.push(ControlNotification::LayoutChanged)?;
        return Ok(());
    }
    if line.starts_with(b"%pause ") || line.starts_with(b"%continue ") {
        return Ok(());
    }
    Ok(())
}

fn complete_block(
    pending: &mut VecDeque<PendingReply>,
    kind: Marker,
    lines: Vec<Vec<u8>>,
) -> Result<(), StreamError> {
    let entry = pending
        .front_mut()
        .ok_or(StreamError::ControlProtocol("reply owner vanished"))?;
    if kind == Marker::Error {
        // tmux skips the rest of a command list after an error, so no more
        // blocks will arrive for this request.
        if let Some(entry) = pending.pop_front() {
            let _result = entry
                .reply
                .send_blocking(Err(StreamError::Tmux(body_error(lines.as_slice()))));
        }
        return Ok(());
    }
    entry.replies.push(ControlReply { lines });
    entry.remaining = entry.remaining.saturating_sub(1);
    if entry.remaining == 0
        && let Some(entry) = pending.pop_front()
    {
        let _result = entry.reply.send_blocking(Ok(entry.replies));
    }
    Ok(())
}

fn append_body(active: &mut Option<ActiveBlock>, line: &[u8]) -> Result<(), StreamError> {
    let block = active
        .as_mut()
        .ok_or(StreamError::ControlProtocol("body without active block"))?;
    block.bytes = block
        .bytes
        .checked_add(line.len())
        .ok_or(StreamError::ControlProtocol("control body overflow"))?;
    if block.bytes > MAX_CONTROL_BODY_BYTES {
        return Err(StreamError::ControlProtocol("control body exceeded bound"));
    }
    block.lines.push(line.to_vec());
    Ok(())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Marker {
    Begin,
    End,
    Error,
}

fn parse_marker(line: &[u8]) -> Option<(Marker, [Vec<u8>; 3])> {
    let mut fields = line.split(|byte| *byte == b' ');
    let kind = match fields.next()? {
        b"%begin" => Marker::Begin,
        b"%end" => Marker::End,
        b"%error" => Marker::Error,
        _ => return None,
    };
    let first = fields.next()?;
    let second = fields.next()?;
    let third = fields.next()?;
    if fields.next().is_some()
        || [first, second, third]
            .iter()
            .any(|field| field.is_empty() || !field.iter().all(u8::is_ascii_digit))
    {
        return None;
    }
    Some((kind, [first.to_vec(), second.to_vec(), third.to_vec()]))
}

fn output_payload<'a>(line: &'a [u8], pane_id: &[u8]) -> Option<&'a [u8]> {
    let rest = line.strip_prefix(b"%output ")?;
    let separator = rest.iter().position(|byte| *byte == b' ')?;
    if &rest[..separator] != pane_id {
        return None;
    }
    Some(&rest[separator + 1..])
}

fn extended_output_payload<'a>(line: &'a [u8], pane_id: &[u8]) -> Option<&'a [u8]> {
    let rest = line.strip_prefix(b"%extended-output ")?;
    let separator = rest.windows(3).position(|window| window == b" : ")?;
    let header = &rest[..separator];
    let observed_pane = header.split(|byte| *byte == b' ').next()?;
    if observed_pane != pane_id {
        return None;
    }
    Some(&rest[separator + 3..])
}

fn decode_tmux_output(encoded: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        if encoded[index] != b'\\' || index + 1 >= encoded.len() {
            decoded.push(encoded[index]);
            index += 1;
            continue;
        }
        if index + 3 < encoded.len()
            && encoded[index + 1..index + 4]
                .iter()
                .all(|byte| (b'0'..=b'7').contains(byte))
        {
            let value = (encoded[index + 1] - b'0') * 64
                + (encoded[index + 2] - b'0') * 8
                + (encoded[index + 3] - b'0');
            decoded.push(value);
            index += 4;
        } else if encoded[index + 1] == b'\\' {
            decoded.push(b'\\');
            index += 2;
        } else {
            decoded.push(b'\\');
            index += 1;
        }
    }
    decoded
}

// tmux can report the launcher (bash or Python) as pane_current_command.
// Follow only the foreground group on this TTY, never background jobs or a
// host-wide process list. No command arguments or session contents are read.
fn foreground_codex(pane_pid: u32) -> bool {
    fn process(pid: u32) -> Option<(bool, u32, u32, u32)> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (name, fields) = stat.rsplit_once(')')?;
        // After comm: state, ppid, pgrp, session, tty_nr, tpgid.
        let mut fields = fields.split_ascii_whitespace();
        let group = fields.nth(2)?.parse().ok()?;
        let tty = fields.nth(1)?.parse().ok()?;
        let foreground = fields.next()?.parse().ok()?;
        Some((name.split_once('(')?.1 == "codex", group, tty, foreground))
    }
    let Some((_, _, tty, foreground)) = process(pane_pid) else {
        return false;
    };
    if tty == 0 || foreground == 0 {
        return false;
    }
    const LIMIT: usize = 32;
    let mut pending = vec![foreground];
    for _ in 0..LIMIT {
        let Some(pid) = pending.pop() else { break };
        let Some((codex, group, device, active)) = process(pid) else {
            continue;
        };
        if group != foreground || device != tty || active != foreground {
            continue;
        }
        if codex {
            return true;
        }
        if let Ok(children) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
            let capacity = LIMIT - pending.len();
            pending.extend(
                children
                    .split_ascii_whitespace()
                    .take(capacity)
                    .filter_map(|s| s.parse::<u32>().ok()),
            );
        }
    }
    false
}

struct PaneState {
    pane_id: String,
    geometry: TerminalGeometry,
    alternate: bool,
    cursor_x: u16,
    cursor_y: u16,
    cursor_visible: bool,
    keypad_cursor: bool,
    wrap: bool,
    insert: bool,
    origin: bool,
    mouse_standard: bool,
    mouse_button: bool,
    mouse_all: bool,
    mouse_sgr: bool,
    bracket_paste: bool,
    history_size: u32,
}

impl PaneState {
    fn parse(line: &[u8]) -> Result<Self, StreamError> {
        let value = std::str::from_utf8(line)
            .map_err(|_| StreamError::ControlProtocol("pane state was not ASCII"))?;
        let fields = value.split('\t').collect::<Vec<_>>();
        if fields.len() != 19 {
            return Err(StreamError::ControlProtocol(
                "pane state field count changed",
            ));
        }
        validate_tmux_pane_id(fields[0])?;
        let _pane_pid = parse_u32(fields[1], "pane pid")?;
        let geometry = TerminalGeometry::new(
            parse_u16(fields[2], "pane width")?,
            parse_u16(fields[3], "pane height")?,
        )?;
        let _pane_dead = flag(fields[5])?;
        Ok(Self {
            pane_id: fields[0].to_owned(),
            geometry,
            alternate: flag(fields[4])?,
            cursor_x: parse_u16(fields[6], "cursor x")?,
            cursor_y: parse_u16(fields[7], "cursor y")?,
            cursor_visible: flag(fields[8])?,
            keypad_cursor: flag(fields[9])?,
            wrap: flag(fields[10])?,
            insert: flag(fields[11])?,
            origin: flag(fields[12])?,
            mouse_standard: flag(fields[13])?,
            mouse_button: flag(fields[14])?,
            mouse_all: flag(fields[15])?,
            mouse_sgr: flag(fields[16])?,
            bracket_paste: flag(fields[17])?,
            history_size: parse_u32(fields[18], "history size")?,
        })
    }
}

fn initial_replay_history_lines(history_size: u32, columns: u16) -> usize {
    let width = usize::from(columns.max(1));
    let geometry_bound = (MAX_INITIAL_REPLAY_JOINED_CELLS / width).max(1);
    usize::try_from(history_size)
        .unwrap_or(usize::MAX)
        .min(MAX_CAPTURE_HISTORY_LINES as usize)
        .min(MAX_INITIAL_REPLAY_HISTORY_LINES)
        .min(geometry_bound)
}

fn build_visible_repaint(
    state: &PaneState,
    rows: u16,
    mut visible: Vec<Vec<u8>>,
) -> Result<Vec<u8>, StreamError> {
    let mut output = Vec::with_capacity(32 * 1024);
    extend_bounded(
        &mut output,
        b"\x1b[?2026h\x1b[0m\x1b[?6l\x1b[4l\x1b[?7l\x1b[?25l\x1b[?1049h\x1b[H",
    )?;
    visible.truncate(usize::from(rows));
    paint_rows(&mut output, visible.as_slice(), false)?;
    mode(&mut output, state.keypad_cursor, b"\x1b[?1h", b"\x1b[?1l")?;
    mode(&mut output, state.wrap, b"\x1b[?7h", b"\x1b[?7l")?;
    mode(&mut output, state.insert, b"\x1b[4h", b"\x1b[4l")?;
    mode(&mut output, state.origin, b"\x1b[?6h", b"\x1b[?6l")?;
    extend_bounded(&mut output, b"\x1b[?1000l\x1b[?1002l\x1b[?1003l")?;
    if state.mouse_all {
        extend_bounded(&mut output, b"\x1b[?1003h")?;
    } else if state.mouse_button {
        extend_bounded(&mut output, b"\x1b[?1002h")?;
    } else if state.mouse_standard {
        extend_bounded(&mut output, b"\x1b[?1000h")?;
    }
    mode(&mut output, state.mouse_sgr, b"\x1b[?1006h", b"\x1b[?1006l")?;
    mode(
        &mut output,
        state.bracket_paste,
        b"\x1b[?2004h",
        b"\x1b[?2004l",
    )?;
    let cursor_y = state.cursor_y.min(rows.saturating_sub(1));
    let cursor = format!(
        "\x1b[{};{}H",
        u32::from(cursor_y) + 1,
        u32::from(state.cursor_x) + 1
    );
    extend_bounded(&mut output, cursor.as_bytes())?;
    extend_bounded(
        &mut output,
        if state.cursor_visible {
            b"\x1b[?25h\x1b[?2026l"
        } else {
            b"\x1b[?25l\x1b[?2026l"
        },
    )?;
    Ok(output)
}

fn build_replay(
    state: &PaneState,
    rows: u16,
    mut history: Vec<Vec<u8>>,
    mut visible: Vec<Vec<u8>>,
) -> Result<Vec<u8>, StreamError> {
    let mut output = Vec::with_capacity(64 * 1024);
    extend_bounded(&mut output, b"\x1b[0m\x1b[?6l\x1b[4l\x1b[?7l\x1b[?25l")?;
    for line in &mut history {
        while line
            .last()
            .is_some_and(|byte| matches!(byte, b' ' | b'\t' | b'\r'))
        {
            line.pop();
        }
    }
    if history.iter().any(|line| !line.is_empty()) {
        extend_bounded(&mut output, b"\x1b[?7h")?;
        paint_rows(&mut output, history.as_slice(), true)?;
        extend_bounded(&mut output, b"\x1b[?7l")?;
    }
    if state.alternate {
        extend_bounded(&mut output, b"\x1b[?1049h")?;
        extend_bounded(&mut output, b"\x1b[2J\x1b[H")?;
    }
    // The browser resets its terminal immediately before this replay. On the
    // normal screen, painting the visible rows after history scrolls the last
    // viewport of history into xterm's scrollback. Clearing here would erase
    // those retained rows instead. The alternate screen starts separately and
    // still needs its own clear/home sequence.
    visible.truncate(usize::from(rows));
    paint_rows(&mut output, visible.as_slice(), false)?;
    mode(&mut output, state.keypad_cursor, b"\x1b[?1h", b"\x1b[?1l")?;
    mode(&mut output, state.wrap, b"\x1b[?7h", b"\x1b[?7l")?;
    mode(&mut output, state.insert, b"\x1b[4h", b"\x1b[4l")?;
    mode(&mut output, state.origin, b"\x1b[?6h", b"\x1b[?6l")?;
    // DEC mouse tracking modes 1000, 1002, and 1003 are mutually exclusive.
    // Reset them as a group before enabling the pane's strongest active mode;
    // resetting an inactive mode after enabling another makes xterm.js report
    // `none` and silently drops browser mouse events.
    extend_bounded(&mut output, b"\x1b[?1000l\x1b[?1002l\x1b[?1003l")?;
    if state.mouse_all {
        extend_bounded(&mut output, b"\x1b[?1003h")?;
    } else if state.mouse_button {
        extend_bounded(&mut output, b"\x1b[?1002h")?;
    } else if state.mouse_standard {
        extend_bounded(&mut output, b"\x1b[?1000h")?;
    }
    mode(&mut output, state.mouse_sgr, b"\x1b[?1006h", b"\x1b[?1006l")?;
    mode(
        &mut output,
        state.bracket_paste,
        b"\x1b[?2004h",
        b"\x1b[?2004l",
    )?;
    let cursor_y = state.cursor_y.min(rows.saturating_sub(1));
    let cursor = format!(
        "\x1b[{};{}H",
        u32::from(cursor_y) + 1,
        u32::from(state.cursor_x) + 1
    );
    extend_bounded(&mut output, cursor.as_bytes())?;
    extend_bounded(
        &mut output,
        if state.cursor_visible {
            b"\x1b[?25h"
        } else {
            b"\x1b[?25l"
        },
    )?;
    Ok(output)
}

fn paint_rows(
    output: &mut Vec<u8>,
    lines: &[Vec<u8>],
    final_newline: bool,
) -> Result<(), StreamError> {
    // Each capture command starts from the default style.
    let mut carried = SgrState::default();
    for (index, line) in lines.iter().enumerate() {
        // Erase with the default background, then restore the style tmux
        // considers active at the start of this captured row.
        extend_bounded(output, b"\x1b[0m\r\x1b[2K")?;
        carried.write_to(output)?;
        extend_bounded(output, line)?;
        extend_bounded(output, b"\x1b[0m")?;
        carried.advance(line);
        if final_newline || index + 1 < lines.len() {
            extend_bounded(output, b"\r\n")?;
        }
    }
    Ok(())
}

/// Stack-allocated bounded SGR parameter token (eliminates per-cell heap Vecs).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SmallParam {
    len: u8,
    bytes: [u8; MAX_SGR_GROUP_BYTES],
}

impl SmallParam {
    fn from_slice(src: &[u8]) -> Option<Self> {
        if src.len() > MAX_SGR_GROUP_BYTES {
            return None;
        }
        let mut bytes = [0_u8; MAX_SGR_GROUP_BYTES];
        bytes[..src.len()].copy_from_slice(src);
        let len = u8::try_from(src.len()).ok()?;
        Some(Self { len, bytes })
    }

    fn as_slice(&self) -> &[u8] {
        &self.bytes[..usize::from(self.len)]
    }

    fn push_byte(&mut self, byte: u8) -> bool {
        let len = usize::from(self.len);
        if len >= MAX_SGR_GROUP_BYTES {
            return false;
        }
        self.bytes[len] = byte;
        self.len = self.len.saturating_add(1);
        true
    }

    fn extend_from_slice(&mut self, src: &[u8]) -> bool {
        let len = usize::from(self.len);
        let Some(end) = len.checked_add(src.len()) else {
            return false;
        };
        if end > MAX_SGR_GROUP_BYTES {
            return false;
        }
        self.bytes[len..end].copy_from_slice(src);
        let Ok(new_len) = u8::try_from(end) else {
            return false;
        };
        self.len = new_len;
        true
    }
}

/// SGR state reconstructed from `capture-pane -e` rows.
///
/// tmux emits SGR changes relative to the previous cell of the same capture,
/// including across row boundaries, so a row whose first cells continue the
/// previous row's style carries no prefix of its own. Replay paints every row
/// from a reset, so the style in effect at the end of the previous row has to
/// be re-emitted; otherwise those cells lose their background (for example
/// the space cells of a Codex popup) until the application repaints them.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct SgrState {
    // bold, dim, italic, underline, blink, inverse, hidden, strike, overline
    attributes: [Option<SmallParam>; SGR_ATTRIBUTE_SLOTS],
    foreground: Option<SmallParam>,
    background: Option<SmallParam>,
    underline_colour: Option<SmallParam>,
}

impl SgrState {
    const BOLD: usize = 0;
    const DIM: usize = 1;
    const ITALIC: usize = 2;
    const UNDERLINE: usize = 3;
    const BLINK: usize = 4;
    const INVERSE: usize = 5;
    const HIDDEN: usize = 6;
    const STRIKE: usize = 7;
    const OVERLINE: usize = 8;

    fn advance(&mut self, line: &[u8]) {
        let mut index = 0;
        while index + 1 < line.len() {
            if line[index] != 0x1b || line[index + 1] != b'[' {
                index += 1;
                continue;
            }
            let start = index + 2;
            let mut end = start;
            while end < line.len() && matches!(line[end], b'0'..=b'9' | b';' | b':') {
                end += 1;
            }
            if line.get(end) == Some(&b'm') {
                self.apply(&line[start..end]);
                index = end + 1;
            } else {
                // Another CSI sequence (for example a private mode); skip it.
                index = start;
            }
        }
    }

    fn apply(&mut self, parameters: &[u8]) {
        let mut groups = parameters.split(|byte| *byte == b';').peekable();
        while let Some(group) = groups.next() {
            if group.len() > MAX_SGR_GROUP_BYTES {
                continue;
            }
            let code_text = group.split(|byte| *byte == b':').next().unwrap_or_default();
            let code = if code_text.is_empty() {
                Some(0)
            } else {
                std::str::from_utf8(code_text)
                    .ok()
                    .and_then(|text| text.parse::<u16>().ok())
            };
            let Some(code) = code else {
                continue;
            };
            match code {
                0 => *self = Self::default(),
                1 => self.attributes[Self::BOLD] = SmallParam::from_slice(group),
                2 => self.attributes[Self::DIM] = SmallParam::from_slice(group),
                3 => self.attributes[Self::ITALIC] = SmallParam::from_slice(group),
                4 if group == b"4:0" => self.attributes[Self::UNDERLINE] = None,
                4 | 21 => self.attributes[Self::UNDERLINE] = SmallParam::from_slice(group),
                5 | 6 => self.attributes[Self::BLINK] = SmallParam::from_slice(group),
                7 => self.attributes[Self::INVERSE] = SmallParam::from_slice(group),
                8 => self.attributes[Self::HIDDEN] = SmallParam::from_slice(group),
                9 => self.attributes[Self::STRIKE] = SmallParam::from_slice(group),
                53 => self.attributes[Self::OVERLINE] = SmallParam::from_slice(group),
                22 => {
                    self.attributes[Self::BOLD] = None;
                    self.attributes[Self::DIM] = None;
                }
                23 => self.attributes[Self::ITALIC] = None,
                24 => self.attributes[Self::UNDERLINE] = None,
                25 => self.attributes[Self::BLINK] = None,
                27 => self.attributes[Self::INVERSE] = None,
                28 => self.attributes[Self::HIDDEN] = None,
                29 => self.attributes[Self::STRIKE] = None,
                55 => self.attributes[Self::OVERLINE] = None,
                30..=37 | 90..=97 => self.foreground = SmallParam::from_slice(group),
                39 => self.foreground = None,
                40..=47 | 100..=107 => self.background = SmallParam::from_slice(group),
                49 => self.background = None,
                59 => self.underline_colour = None,
                38 | 48 | 58 => {
                    let colour = if group.contains(&b':') {
                        SmallParam::from_slice(group)
                    } else {
                        // Semicolon form consumes `5;n` or `2;r;g;b`.
                        let extra = match groups.peek().copied() {
                            Some(b"5") => 2,
                            Some(b"2") => 4,
                            _ => 0,
                        };
                        let mut ok = true;
                        let mut value = SmallParam::from_slice(group);
                        for _ in 0..extra {
                            let Some(part) = groups.next() else {
                                break;
                            };
                            if let Some(ref mut v) = value {
                                if !v.push_byte(b';') || !v.extend_from_slice(part) {
                                    ok = false;
                                }
                            }
                        }
                        if ok { value } else { None }
                    };
                    if let Some(colour) = colour {
                        match code {
                            38 => self.foreground = Some(colour),
                            48 => self.background = Some(colour),
                            _ => self.underline_colour = Some(colour),
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn write_to(&self, output: &mut Vec<u8>) -> Result<(), StreamError> {
        let mut stack_buf = [0_u8; 512];
        let mut pos = 0_usize;
        for part in self
            .attributes
            .iter()
            .flatten()
            .chain(self.foreground.iter())
            .chain(self.background.iter())
            .chain(self.underline_colour.iter())
        {
            let separator: &[u8] = if pos == 0 { b"\x1b[" } else { b";" };
            let slice = part.as_slice();
            let needed = pos + separator.len() + slice.len() + 1;
            if needed > stack_buf.len() {
                return Ok(());
            }
            stack_buf[pos..pos + separator.len()].copy_from_slice(separator);
            pos += separator.len();
            stack_buf[pos..pos + slice.len()].copy_from_slice(slice);
            pos += slice.len();
        }
        if pos == 0 {
            return Ok(());
        }
        stack_buf[pos] = b'm';
        pos += 1;
        extend_bounded(output, &stack_buf[..pos])
    }
}

fn mode(output: &mut Vec<u8>, enabled: bool, set: &[u8], reset: &[u8]) -> Result<(), StreamError> {
    extend_bounded(output, if enabled { set } else { reset })
}

fn extend_bounded(output: &mut Vec<u8>, bytes: &[u8]) -> Result<(), StreamError> {
    let projected = output
        .len()
        .checked_add(bytes.len())
        .ok_or(StreamError::ControlProtocol("replay length overflow"))?;
    if projected > MAX_REPLAY_BYTES {
        return Err(StreamError::ControlProtocol(
            "terminal replay exceeded bound",
        ));
    }
    output.extend_from_slice(bytes);
    Ok(())
}

fn refresh_pane_action(pane_id: &str, action: &str) -> Result<String, StreamError> {
    validate_tmux_pane_id(pane_id)?;
    if !matches!(action, "pause" | "continue") {
        return Err(StreamError::ControlProtocol(
            "tmux pane output action is invalid",
        ));
    }
    Ok(format!("refresh-client -A '{pane_id}:{action}'"))
}

fn validate_tmux_target(value: &str) -> Result<(), StreamError> {
    if value.is_empty()
        || value.len() > 256
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'%' | b'+')
        })
    {
        return Err(StreamError::ControlProtocol(
            "tmux target contains unsupported characters",
        ));
    }
    Ok(())
}

fn validate_tmux_pane_id(value: &str) -> Result<(), StreamError> {
    if value.len() < 2
        || value.len() > 32
        || !value.starts_with('%')
        || !value[1..].bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(StreamError::ControlProtocol(
            "tmux pane identity is invalid",
        ));
    }
    Ok(())
}

fn validate_termdeck_id(value: &str) -> Result<(), StreamError> {
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(StreamError::ClientProtocol("pane identity is invalid"));
    }
    Ok(())
}

fn flag(value: &str) -> Result<bool, StreamError> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(StreamError::ControlProtocol("tmux flag is invalid")),
    }
}

fn parse_u16(value: &str, field: &'static str) -> Result<u16, StreamError> {
    value
        .parse()
        .map_err(|_| StreamError::ControlProtocol(field))
}

fn parse_u32(value: &str, field: &'static str) -> Result<u32, StreamError> {
    value
        .parse()
        .map_err(|_| StreamError::ControlProtocol(field))
}

fn trim_line_ending(line: &mut Vec<u8>) {
    if line.last() == Some(&b'\n') {
        line.pop();
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
}

fn body_error(lines: &[Vec<u8>]) -> String {
    let mut joined = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            joined.push(b' ');
        }
        let remaining = 2_048usize.saturating_sub(joined.len());
        if remaining == 0 {
            break;
        }
        joined.extend_from_slice(&line[..line.len().min(remaining)]);
    }
    let value = String::from_utf8_lossy(joined.as_slice()).trim().to_owned();
    if value.is_empty() {
        "tmux command failed".to_owned()
    } else {
        value
    }
}

fn bounded_lossy(value: &[u8]) -> String {
    String::from_utf8_lossy(&value[..value.len().min(2_048)])
        .trim()
        .to_owned()
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{
        CONTROL_FLAGS_VIEWER, CONTROL_FLAGS_WRITER, CONTROL_MODE_ARGUMENT, ClientEvent,
        ControlNotification, InputKind, MAX_APPLICATION_SCROLL_PAGES,
        MAX_INITIAL_REPLAY_JOINED_CELLS, MAX_OUTPUT_FRAME_BYTES, MAX_PENDING_OUTPUT_BYTES,
        OutputQueue, PANE_STATE_FORMAT, PaneState, PendingReply, StreamError, SyncObservation,
        SyncOutputTracker, TerminalGeometry, WsSink, application_scroll_command, build_replay,
        decode_tmux_output, extended_output_payload, handle_control_line,
        initial_replay_history_lines, is_mouse_wheel_packet, mouse_wheel_command, output_payload,
        parse_input_frame, parse_marker, refresh_pane_action, send_batch_acks, validate_geometry,
    };
    use asupersync::Cx;
    use asupersync::bytes::Bytes;
    use asupersync::channel::{mpsc, oneshot};
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::time::{sleep, wall_now};
    use asupersync::web::websocket::Message;
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn test_runtime() -> Runtime {
        RuntimeBuilder::current_thread()
            .build()
            .unwrap_or_else(|error| panic!("test runtime: {error}"))
    }

    #[test]
    fn application_scroll_admits_only_fenced_page_navigation() {
        for (bytes, key) in [
            (b"\x1b[5~".as_slice(), "PageUp"),
            (b"\x1b[6~".as_slice(), "PageDown"),
        ] {
            let mut frame = vec![3];
            frame.extend_from_slice(&7_u64.to_be_bytes());
            frame.extend_from_slice(bytes);
            let (sequence, payload, kind) = parse_input_frame(&frame)
                .unwrap_or_else(|error| panic!("valid application scroll: {error}"));
            assert_eq!(sequence, 7);
            assert_eq!(payload, bytes);
            assert_eq!(kind, InputKind::ApplicationScroll);
            assert_eq!(kind.domain(), b"websocket-application-scroll");
            let command = application_scroll_command("%7", bytes)
                .unwrap_or_else(|error| panic!("valid application scroll command: {error}"));
            assert!(command.contains("#{alternate_on}"));
            assert!(command.contains("#{!:"));
            assert!(command.ends_with(&format!("'send-keys -N 1 -t %7 {key}'")));
            for count in 2..=MAX_APPLICATION_SCROLL_PAGES {
                let repeated = bytes.repeat(count);
                frame.truncate(9);
                frame.extend_from_slice(&repeated);
                assert!(parse_input_frame(&frame).is_ok());
                let command = application_scroll_command("%7", &repeated)
                    .unwrap_or_else(|error| panic!("valid bounded scroll batch: {error}"));
                assert!(command.ends_with(&format!("'send-keys -N {count} -t %7 {key}'")));
            }
            assert!(
                application_scroll_command("%7", &bytes.repeat(MAX_APPLICATION_SCROLL_PAGES + 1))
                    .is_err()
            );
        }
        for bytes in [
            b"\x1b[A".as_slice(),
            b"\x1b[5~\x1b[6~",
            b"run-shell x",
            b"\x1b[5;2~",
            b"\x1b[5~\x1b[5",
            b"\x1b[5~\0\0\0\0",
            b"",
        ] {
            let mut frame = vec![3];
            frame.extend_from_slice(&7_u64.to_be_bytes());
            frame.extend_from_slice(bytes);
            assert!(parse_input_frame(&frame).is_err());
            assert!(application_scroll_command("%7", bytes).is_err());
        }
        assert!(application_scroll_command("%7; kill-session", b"\x1b[5~").is_err());
    }

    #[test]
    fn tmux_control_mode_and_state_format_are_pipe_safe() {
        assert_eq!(CONTROL_MODE_ARGUMENT, "-C");
        assert_eq!(
            PANE_STATE_FORMAT
                .as_bytes()
                .iter()
                .filter(|byte| **byte == b'\t')
                .count(),
            18
        );
        assert!(
            !PANE_STATE_FORMAT
                .as_bytes()
                .windows(2)
                .any(|window| window == b"\\t")
        );

        let state =
            PaneState::parse(b"%7\t123\t120\t40\t1\t0\t4\t5\t1\t0\t1\t0\t0\t1\t0\t0\t1\t1\t42")
                .unwrap_or_else(|error| panic!("pane state: {error}"));
        assert_eq!(state.pane_id, "%7");
        assert_eq!(
            state.geometry,
            TerminalGeometry {
                cols: 120,
                rows: 40
            }
        );
        assert!(state.alternate);
        assert_eq!(state.cursor_x, 4);
        assert_eq!(state.cursor_y, 5);
        assert_eq!(state.history_size, 42);
        assert_eq!(
            refresh_pane_action("%7", "pause")
                .unwrap_or_else(|error| panic!("pause command: {error}")),
            "refresh-client -A '%7:pause'"
        );
        assert_eq!(
            refresh_pane_action("%7", "continue")
                .unwrap_or_else(|error| panic!("continue command: {error}")),
            "refresh-client -A '%7:continue'"
        );
        assert!(refresh_pane_action("%7", "run-shell").is_err());
        assert_eq!(MAX_INITIAL_REPLAY_JOINED_CELLS, 4_000_000);
        assert!(CONTROL_FLAGS_VIEWER.contains("ignore-size"));
        assert!(CONTROL_FLAGS_WRITER.contains("!ignore-size"));
    }

    #[test]
    fn current_state_selects_non_first_adopted_pane_and_rejects_missing_identity() {
        let rt = test_runtime();
        let handle = rt.handle();
        rt.block_on(async move {
            let cx = crate::current_cx();
            let first = b"%3\t100\t80\t24\t0\t0\t0\t0\t1\t0\t1\t0\t0\t0\t0\t0\t0\t0\t0";
            let adopted = b"%7\t123\t120\t40\t1\t0\t4\t5\t1\t0\t1\t0\t0\t1\t0\t0\t1\t1\t42";
            for lines in [
                vec![first.to_vec(), adopted.to_vec()],
                vec![first.to_vec()],
                vec![adopted.to_vec(), adopted.to_vec()],
            ] {
                let expected_success = lines.len() == 2 && lines[0].as_slice() == first;
                let (request_tx, mut request_rx) = mpsc::channel::<super::CommandRequest>(1);
                let (_output_tx, output_rx) = mpsc::unbounded_channel();
                let actor_cx = cx.clone();
                let actor = handle.spawn(async move {
                    let request = request_rx
                        .recv(&actor_cx)
                        .await
                        .unwrap_or_else(|error| panic!("state command was not sent: {error}"));
                    assert_eq!(
                        request.command,
                        format!("list-panes -t %7 -F '{}'", PANE_STATE_FORMAT)
                    );
                    assert!(
                        request
                            .reply
                            .send_blocking(Ok(vec![super::ControlReply { lines }]))
                            .is_ok()
                    );
                });
                let mut control = super::TmuxControl {
                    request_tx,
                    output_rx,
                    pending_output: Arc::new(AtomicUsize::new(0)),
                    deferred: None,
                    next_barrier: 0,
                    shutdown_tx: None,
                    actor,
                    input_spawn_ctx: None,
                    input_spawn_attempts: 0,
                    input_control: None,
                    command_timeout: std::time::Duration::from_secs(1),
                    pane_id: "%7".to_owned(),
                    target: "%7".to_owned(),
                };
                let result = control.current_state(&cx).await;
                if expected_success {
                    let state = result.unwrap_or_else(|error| panic!("adopted state: {error}"));
                    assert_eq!(state.pane_id, "%7");
                    assert_eq!(
                        state.geometry,
                        TerminalGeometry {
                            cols: 120,
                            rows: 40
                        }
                    );
                    assert!(state.alternate);
                    assert_eq!(state.history_size, 42);
                } else {
                    assert!(matches!(result, Err(StreamError::ControlProtocol(_))));
                }
                control.shutdown().await;
            }
        });
    }

    #[test]
    fn initial_history_replay_retains_configured_depth_at_any_valid_geometry() {
        assert_eq!(initial_replay_history_lines(u32::MAX, 2), 4_000);
        assert_eq!(initial_replay_history_lines(u32::MAX, 80), 4_000);
        assert_eq!(initial_replay_history_lines(u32::MAX, 181), 4_000);
        assert_eq!(initial_replay_history_lines(u32::MAX, 1_000), 4_000);
        assert_eq!(initial_replay_history_lines(2_000, 181), 2_000);
        assert_eq!(initial_replay_history_lines(7, 1_000), 7);
    }

    #[test]
    fn initial_replay_executes_single_control_round_trip_and_bounds_history() {
        let rt = test_runtime();
        let handle = rt.handle();
        rt.block_on(async move {
            let cx = crate::current_cx();
            for (history_size, raw_history) in [
                (0_u32, vec![b"spurious-row-0".to_vec()]),
                (
                    2_u32,
                    vec![b"old-0".to_vec(), b"old-1".to_vec(), b"old-2".to_vec()],
                ),
            ] {
                let state_line = format!(
                    "%7\t123\t80\t24\t0\t0\t0\t0\t1\t0\t1\t0\t0\t0\t0\t0\t0\t0\t{history_size}"
                )
                .into_bytes();
                let (request_tx, mut request_rx) = mpsc::channel::<super::CommandRequest>(2);
                let (output_tx, output_rx) = mpsc::unbounded_channel();
                let _ = output_tx.send(ControlNotification::ReplayBarrier(1));
                let actor_cx = cx.clone();
                let actor = handle.spawn(async move {
                    let request = request_rx
                        .recv(&actor_cx)
                        .await
                        .unwrap_or_else(|error| panic!("replay block was not sent: {error}"));
                    assert!(request.command.contains("refresh-client -A '%7:pause'"));
                    assert!(
                        request
                            .command
                            .contains("capture-pane -epq -t %7 -J -S -4000 -E -1")
                    );
                    assert!(request.command.contains("capture-pane -epq -t %7 -N"));
                    assert!(request.command.contains("refresh-client -A '%7:continue'"));
                    assert!(
                        request
                            .reply
                            .send_blocking(Ok(vec![
                                super::ControlReply { lines: Vec::new() },
                                super::ControlReply {
                                    lines: vec![state_line],
                                },
                                super::ControlReply { lines: raw_history },
                                super::ControlReply {
                                    lines: vec![b"visible-live-row".to_vec()],
                                },
                                super::ControlReply { lines: Vec::new() },
                            ]))
                            .is_ok()
                    );
                    assert!(request_rx.try_recv().is_err());
                });
                let mut control = super::TmuxControl {
                    request_tx,
                    output_rx,
                    pending_output: Arc::new(AtomicUsize::new(0)),
                    deferred: None,
                    next_barrier: 0,
                    shutdown_tx: None,
                    actor,
                    input_spawn_ctx: None,
                    input_spawn_attempts: 0,
                    input_control: None,
                    command_timeout: std::time::Duration::from_secs(1),
                    pane_id: "%7".to_owned(),
                    target: "%7".to_owned(),
                };
                let snapshot = control
                    .initial_replay(&cx)
                    .await
                    .unwrap_or_else(|error| panic!("single-trip replay: {error}"));
                assert_eq!(snapshot.geometry, TerminalGeometry { cols: 80, rows: 24 });
                assert!(
                    snapshot
                        .bytes
                        .windows(b"visible-live-row".len())
                        .any(|w| w == b"visible-live-row")
                );
                if history_size == 0 {
                    assert!(
                        !snapshot
                            .bytes
                            .windows(b"spurious-row-0".len())
                            .any(|w| w == b"spurious-row-0")
                    );
                } else {
                    assert!(
                        !snapshot
                            .bytes
                            .windows(b"old-0".len())
                            .any(|w| w == b"old-0")
                    );
                    assert!(
                        snapshot
                            .bytes
                            .windows(b"old-1".len())
                            .any(|w| w == b"old-1")
                    );
                    assert!(
                        snapshot
                            .bytes
                            .windows(b"old-2".len())
                            .any(|w| w == b"old-2")
                    );
                }
                control.shutdown().await;
            }
        });
    }

    #[test]
    fn replay_keeps_distant_normal_screen_history_in_one_terminal_stream() {
        let state = PaneState {
            pane_id: "%1".to_owned(),
            geometry: TerminalGeometry {
                cols: 181,
                rows: 49,
            },
            alternate: false,
            cursor_x: 0,
            cursor_y: 48,
            cursor_visible: true,
            keypad_cursor: false,
            wrap: true,
            insert: false,
            origin: false,
            mouse_standard: false,
            mouse_button: false,
            mouse_all: false,
            mouse_sgr: false,
            bracket_paste: false,
            history_size: 2_000,
        };
        let history = (0..2_000)
            .map(|index| format!("history-row-{index:04}").into_bytes())
            .collect();
        let replay = build_replay(&state, 49, history, vec![b"live-row".to_vec()])
            .unwrap_or_else(|error| panic!("replay: {error}"));
        for marker in [
            b"history-row-0000".as_slice(),
            b"history-row-1999",
            b"live-row",
        ] {
            assert!(replay.windows(marker.len()).any(|window| window == marker));
        }
        assert_eq!(
            replay
                .windows(2)
                .filter(|window| *window == b"\r\n")
                .count(),
            2_000
        );
        assert!(replay.len() < super::MAX_REPLAY_BYTES);
    }

    #[test]
    fn oversized_replay_still_fails_closed() {
        let state = plain_state();
        let source = vec![b'x'; super::MAX_REPLAY_BYTES];
        assert!(matches!(
            build_replay(&state, 24, vec![source], vec![b"visible".to_vec()]),
            Err(StreamError::ControlProtocol(
                "terminal replay exceeded bound"
            ))
        ));
    }

    #[test]
    fn tmux_output_decoder_preserves_exact_bytes() {
        assert_eq!(
            decode_tmux_output(br"A\015B\\C\303\251"),
            b"A\rB\\C\xc3\xa9"
        );
        assert_eq!(output_payload(br"%output %7 hi", b"%7"), Some(&b"hi"[..]));
        assert_eq!(output_payload(br"%output %8 hi", b"%7"), None);
        assert_eq!(
            extended_output_payload(br"%extended-output %7 12 : delayed\015", b"%7"),
            Some(&br"delayed\015"[..])
        );
        assert_eq!(
            extended_output_payload(br"%extended-output %8 12 : delayed", b"%7"),
            None
        );
    }

    #[test]
    fn marker_parser_rejects_lookalikes() {
        assert!(parse_marker(b"%begin 1 2 3").is_some());
        assert!(parse_marker(b"%begin one 2 3").is_none());
        assert!(parse_marker(b"%end 1 2 3 extra").is_none());
    }

    #[test]
    fn binary_input_frame_is_bounded_and_sequenced() {
        let mut frame = vec![1];
        frame.extend_from_slice(&7_u64.to_be_bytes());
        frame.extend_from_slice(b"abc");
        let (sequence, bytes, kind) =
            parse_input_frame(frame.as_slice()).unwrap_or_else(|error| panic!("frame: {error}"));
        assert_eq!(sequence, 7);
        assert_eq!(bytes, b"abc");
        assert_eq!(kind, InputKind::Raw);
        assert!(matches!(
            parse_input_frame(&[1; 9]),
            Err(StreamError::ClientProtocol(_))
        ));
    }

    #[test]
    fn wheel_frames_admit_bounded_identical_vertical_mouse_reports() {
        for packet in [
            &b"\x1b[<64;1;2M"[..],
            &b"\x1b[<65;1000;500M"[..],
            &b"\x1b[<92;10;20M"[..],
            &b"\x1b[<64;0;0M"[..],
            &b"\x1b[M\x60\x21\x22"[..],
            &b"\x1b[M\x61\xfe\xff"[..],
        ] {
            let mut frame = vec![2];
            frame.extend_from_slice(&8_u64.to_be_bytes());
            frame.extend_from_slice(packet);
            let (sequence, bytes, kind) =
                parse_input_frame(&frame).unwrap_or_else(|error| panic!("wheel frame: {error}"));
            assert_eq!(sequence, 8);
            assert_eq!(bytes, packet);
            assert_eq!(kind, InputKind::MouseWheel);
            assert_ne!(kind.domain(), InputKind::Raw.domain());
        }
        for packet in [
            &b"\x1b[A"[..],
            &b"\x14\x1b[A"[..],
            &b"\x1b[<0;1;2M"[..],
            &b"\x1b[<66;1;2M"[..],
            &b"\x1b[<64;1;2m"[..],
            &b"\x1b[<64;-1;2M"[..],
            &b"\x1b[<64;1;2;3M"[..],
            &b"\x1b[<64;1;2M\x1b[<65;1;2M"[..],
            &b"\x1b[<64;1;2M\ncommand"[..],
            &b"\x1b[M\x60\x20\x22"[..],
            &b"\x1b[M\x20\x21\x22"[..],
            &b"\x1b[<64;1234567;1M"[..],
        ] {
            let mut frame = vec![2];
            frame.extend_from_slice(&8_u64.to_be_bytes());
            frame.extend_from_slice(packet);
            assert!(!is_mouse_wheel_packet(packet));
            assert!(matches!(
                parse_input_frame(&frame),
                Err(StreamError::ClientProtocol(_))
            ));
        }
        assert!(!is_mouse_wheel_packet(&[b'0'; 65]));
        for packet in [&b"\x1b[<64;1;2M"[..], &b"\x1b[M\x61\x22\x23"[..]] {
            for count in 1..=8 {
                let batch = packet.repeat(count);
                assert!(is_mouse_wheel_packet(&batch));
                let mut frame = vec![2];
                frame.extend_from_slice(&9_u64.to_be_bytes());
                frame.extend_from_slice(&batch);
                let (_, parsed, kind) = parse_input_frame(&frame)
                    .unwrap_or_else(|error| panic!("bounded wheel batch: {error}"));
                assert_eq!(parsed, batch);
                assert_eq!(kind, InputKind::MouseWheel);
            }
            assert!(!is_mouse_wheel_packet(&packet.repeat(9)));
            let mut truncated = packet.repeat(2);
            truncated.pop();
            assert!(!is_mouse_wheel_packet(&truncated));
        }
        for tail in [
            &b"\x1b[<65;1;2M"[..],
            &b"\x1b[<64;2;2M"[..],
            &b"\x1b[<68;1;2M"[..],
            &b"\x1b[M\x60\x21\x22"[..],
            b"typed input",
        ] {
            let mut mixed = b"\x1b[<64;1;2M".to_vec();
            mixed.extend_from_slice(tail);
            assert!(!is_mouse_wheel_packet(&mixed));
        }
    }

    #[test]
    fn wheel_commands_are_hex_encoded_and_guarded_by_current_mouse_mode() {
        let command = mouse_wheel_command("%7", b"\x1b[<64;1;2M")
            .unwrap_or_else(|error| panic!("wheel command: {error}"));
        assert_eq!(
            command,
            "if-shell -F -t %7 '#{&&:#{||:#{mouse_standard_flag},#{||:#{mouse_button_flag},#{mouse_all_flag}}},#{==:#{mouse_sgr_flag},1}}' 'send-keys -t %7 -H 1b 5b 3c 36 34 3b 31 3b 32 4d'"
        );
        assert!(mouse_wheel_command("%7; kill-session", b"\x1b[<64;1;2M").is_err());
        assert!(mouse_wheel_command("%7", b"\x1b[A").is_err());
    }

    #[test]
    fn pure_mouse_motion_is_passive_but_click_and_keyboard_intent_are_preserved() {
        for packet in [
            &b"\x1b[<35;5;3M"[..],
            &b"\x1b[<32;5;3M\x1b[<63;6;4M"[..],
            &b"\x1b[MC\x22\x23"[..],
            &b"\x1b[<35;5;3M\x1b[MC\x22\x23"[..],
        ] {
            let mut frame = vec![1];
            frame.extend_from_slice(&1_u64.to_be_bytes());
            frame.extend_from_slice(packet);
            let (_, bytes, kind) =
                parse_input_frame(&frame).unwrap_or_else(|error| panic!("motion frame: {error}"));
            assert_eq!(bytes, packet);
            assert_eq!(kind, InputKind::MouseMotion);
            assert_ne!(kind.domain(), InputKind::Raw.domain());
            frame[0] = 2;
            assert!(parse_input_frame(&frame).is_err());
        }
        for packet in [
            &b"\x1b[<0;5;3M"[..],
            &b"\x1b[<0;5;3m"[..],
            &b"\x1b[<35;5;3Mhello"[..],
            &b"\x1b[<35;5;3M\x1b[<0;5;3M"[..],
            &b"\x1b[<35;5;3"[..],
            &b"hello"[..],
        ] {
            let mut frame = vec![1];
            frame.extend_from_slice(&1_u64.to_be_bytes());
            frame.extend_from_slice(packet);
            let (_, _, kind) =
                parse_input_frame(&frame).unwrap_or_else(|error| panic!("ordinary frame: {error}"));
            assert_eq!(kind, InputKind::Raw);
        }
    }

    #[test]
    fn replay_restores_ansi_modes_and_cursor() {
        let state = PaneState {
            pane_id: "%1".to_owned(),
            geometry: TerminalGeometry { cols: 80, rows: 24 },
            alternate: true,
            cursor_x: 4,
            cursor_y: 2,
            cursor_visible: true,
            keypad_cursor: true,
            wrap: true,
            insert: false,
            origin: false,
            mouse_standard: true,
            mouse_button: false,
            mouse_all: false,
            mouse_sgr: true,
            bracket_paste: true,
            history_size: 1,
        };
        let replay = build_replay(
            &state,
            24,
            vec![b"history".to_vec()],
            vec![b"\x1b[31mred".to_vec()],
        )
        .unwrap_or_else(|error| panic!("replay: {error}"));
        for expected in [
            &b"\x1b[?1049h"[..],
            &b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1000h"[..],
            &b"\x1b[?1006h"[..],
            &b"\x1b[?2004h"[..],
            &b"\x1b[3;5H"[..],
            &b"\x1b[31m"[..],
        ] {
            assert!(
                replay
                    .windows(expected.len())
                    .any(|window| window == expected),
                "missing replay sequence {expected:?}"
            );
        }
    }

    #[test]
    fn geometry_has_explicit_limits() {
        assert!(validate_geometry(80, 24).is_ok());
        assert!(validate_geometry(1, 24).is_err());
        assert!(validate_geometry(80, 501).is_err());
    }

    fn plain_state() -> PaneState {
        PaneState {
            pane_id: "%1".to_owned(),
            geometry: TerminalGeometry { cols: 80, rows: 24 },
            alternate: false,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            keypad_cursor: false,
            wrap: true,
            insert: false,
            origin: false,
            mouse_standard: false,
            mouse_button: false,
            mouse_all: false,
            mouse_sgr: false,
            bracket_paste: false,
            history_size: 0,
        }
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle)
    }

    #[test]
    fn replay_carries_sgr_state_across_captured_rows() {
        // tmux 3.7c `capture-pane -e -N`: a popup row that continues the
        // previous row's background is captured without an SGR prefix.
        let visible = vec![
            b"\x1b[48;2;30;30;30m    AAA".to_vec(),
            b"    BBB".to_vec(),
            b"\x1b[1;38:2::216:230:242mX\x1b[22;49mY".to_vec(),
            b"Z".to_vec(),
            b"\x1b[4;7;38;5;196mQ\x1b[?25l\x1b[m".to_vec(),
            b"R".to_vec(),
        ];
        let history = vec![b"\x1b[44mhistory".to_vec(), b"tail".to_vec()];
        let mut state = plain_state();
        state.history_size = 2;
        let replay = build_replay(&state, 24, history, visible)
            .unwrap_or_else(|error| panic!("replay: {error}"));
        assert!(contains(
            &replay,
            b"\x1b[0m\r\x1b[2K\x1b[48;2;30;30;30m    BBB"
        ));
        assert!(contains(
            &replay,
            b"\x1b[0m\r\x1b[2K\x1b[48;2;30;30;30m\x1b[1;38:2::216:230:242mX"
        ));
        // 22 clears bold and 49 the background; only the colour is carried.
        assert!(contains(
            &replay,
            b"\x1b[0m\r\x1b[2K\x1b[38:2::216:230:242mZ"
        ));
        // An empty SGR is a full reset, and private CSI sequences are ignored.
        assert!(contains(&replay, b"\x1b[0m\r\x1b[2KR"));
        // History and the visible screen are separate captures, but the
        // normal-screen replay must not clear the last history viewport.
        assert!(contains(&replay, b"\x1b[0m\r\x1b[2K\x1b[44mtail"));
        assert!(contains(
            &replay,
            b"\r\n\x1b[?7l\x1b[0m\r\x1b[2K\x1b[48;2;30;30;30m    AAA"
        ));
        assert!(!contains(&replay, b"\x1b[2J\x1b[H"));
    }

    #[test]
    fn replay_enables_autowrap_for_joined_history_and_disables_for_visible() {
        let wrapped_history = vec![b"x".repeat(140)];
        let visible = vec![b"visible-row".to_vec()];
        let mut state = plain_state();
        state.history_size = 1;
        state.wrap = true;
        let replay = build_replay(&state, 24, wrapped_history.clone(), visible.clone())
            .unwrap_or_else(|error| panic!("replay wrap=true: {error}"));
        let history_pos = replay
            .windows(10)
            .position(|window| window == b"xxxxxxxxxx")
            .unwrap_or_else(|| panic!("missing joined history row"));
        let visible_pos = replay
            .windows(11)
            .position(|window| window == b"visible-row")
            .unwrap_or_else(|| panic!("missing visible row"));
        assert!(
            contains(&replay[..history_pos], b"\x1b[?7h"),
            "DECAWM must be enabled before joined history rows"
        );
        assert!(
            contains(&replay[history_pos..visible_pos], b"\x1b[?7l"),
            "DECAWM must be disabled before painting visible screen rows"
        );
        assert!(
            contains(&replay[visible_pos..], b"\x1b[?7h"),
            "DECAWM must be restored when pane wrap_flag is enabled"
        );

        state.wrap = false;
        let replay_nowrap = build_replay(&state, 24, wrapped_history, visible.clone())
            .unwrap_or_else(|error| panic!("replay wrap=false: {error}"));
        let visible_pos_nowrap = replay_nowrap
            .windows(11)
            .position(|window| window == b"visible-row")
            .unwrap_or_else(|| panic!("missing visible row in nowrap replay"));
        assert!(
            !contains(&replay_nowrap[visible_pos_nowrap..], b"\x1b[?7h"),
            "DECAWM must stay disabled when pane wrap_flag is disabled"
        );

        state.history_size = 0;
        let replay_empty = build_replay(&state, 24, Vec::new(), visible)
            .unwrap_or_else(|error| panic!("replay empty history: {error}"));
        let visible_pos_empty = replay_empty
            .windows(11)
            .position(|window| window == b"visible-row")
            .unwrap_or_else(|| panic!("missing visible row in empty-history replay"));
        assert!(
            !contains(&replay_empty[..visible_pos_empty], b"\x1b[?7h"),
            "empty history should not toggle DECAWM on before visible rows"
        );
    }

    fn output_queue() -> (
        OutputQueue,
        mpsc::UnboundedReceiver<ControlNotification>,
        Arc<AtomicUsize>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let pending_bytes = Arc::new(AtomicUsize::new(0));
        (
            OutputQueue {
                tx,
                pending_bytes: Arc::clone(&pending_bytes),
            },
            rx,
            pending_bytes,
        )
    }

    fn feed(lines: &[&[u8]], pending: &mut VecDeque<PendingReply>, output: &OutputQueue) {
        let mut greeting = false;
        let mut ready = None;
        let mut active = None;
        for line in lines {
            handle_control_line(
                line,
                "%1",
                false,
                &mut greeting,
                &mut ready,
                pending,
                &mut active,
                output,
            )
            .unwrap_or_else(|error| panic!("control line {line:?}: {error}"));
        }
    }

    fn pending_reply(
        remaining: usize,
        barrier: Option<u64>,
    ) -> (
        PendingReply,
        oneshot::Receiver<Result<Vec<super::ControlReply>, StreamError>>,
    ) {
        let (reply, receiver) = oneshot::channel();
        (
            PendingReply {
                reply,
                remaining,
                barrier,
                replies: Vec::new(),
            },
            receiver,
        )
    }

    #[test]
    fn command_list_blocks_follow_the_replay_barrier() {
        let (output, mut notifications, _pending_bytes) = output_queue();
        let (entry, mut receiver) = pending_reply(3, Some(7));
        let mut pending = VecDeque::from([entry]);
        // Framing observed from tmux 3.7c for `pause ; list-panes ; continue`:
        // one block per command, %pause/%continue inside their own block.
        feed(
            &[
                b"%output %1 stale",
                b"%begin 1790621011 300 1",
                b"%pause %1",
                b"%end 1790621011 300 1",
                b"%begin 1790621011 301 1",
                b"state",
                b"%end 1790621011 301 1",
                b"%begin 1790621011 302 1",
                b"%continue %1",
                b"%end 1790621011 302 1",
                b"%output %1 fresh",
            ],
            &mut pending,
            &output,
        );
        let replies = receiver
            .try_recv()
            .unwrap_or_else(|error| panic!("reply: {error}"))
            .unwrap_or_else(|error| panic!("tmux: {error}"));
        let bodies: Vec<Vec<Vec<u8>>> = replies.into_iter().map(|reply| reply.lines).collect();
        assert_eq!(
            bodies,
            vec![
                vec![b"%pause %1".to_vec()],
                vec![b"state".to_vec()],
                vec![b"%continue %1".to_vec()]
            ]
        );
        assert!(pending.is_empty());
        let mut order = Vec::new();
        while let Ok(notification) = notifications.try_recv() {
            order.push(match notification {
                ControlNotification::Output(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                ControlNotification::ReplayBarrier(value) => format!("barrier-{value}"),
                ControlNotification::LayoutChanged => "layout".to_owned(),
            });
        }
        assert_eq!(order, ["stale", "barrier-7", "fresh"]);
    }

    #[test]
    fn command_list_error_completes_request_and_keeps_replies_aligned() {
        let (output, _notifications, _pending_bytes) = output_queue();
        let (first, mut first_receiver) = pending_reply(3, None);
        let (second, mut second_receiver) = pending_reply(1, None);
        let mut pending = VecDeque::from([first, second]);
        // tmux 3.7c skips the rest of a command list after `%error`.
        feed(
            &[
                b"%begin 1 20 1",
                b"A",
                b"%end 1 20 1",
                b"%begin 1 21 1",
                b"can't find pane: %999",
                b"%error 1 21 1",
                b"%begin 1 22 1",
                b"next",
                b"%end 1 22 1",
            ],
            &mut pending,
            &output,
        );
        assert!(matches!(
            first_receiver.try_recv(),
            Ok(Err(StreamError::Tmux(message))) if message == "can't find pane: %999"
        ));
        let second = second_receiver
            .try_recv()
            .unwrap_or_else(|error| panic!("reply: {error}"))
            .unwrap_or_else(|error| panic!("tmux: {error}"));
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].lines, vec![b"next".to_vec()]);
        assert!(pending.is_empty());
    }

    #[test]
    fn viewer_output_is_coalesced_in_order_and_discarded_only_before_barrier() {
        let rt = test_runtime();
        let handle = rt.handle();
        rt.block_on(async move {
            let cx = crate::current_cx();
            let (output, output_rx, pending_output) = output_queue();
            let (request_tx, _request_rx) = mpsc::channel(1);
            let mut control = super::TmuxControl {
                request_tx,
                output_rx,
                pending_output: Arc::clone(&pending_output),
                deferred: None,
                next_barrier: 0,
                shutdown_tx: None,
                actor: handle.spawn(async {}),
                input_spawn_ctx: None,
                input_spawn_attempts: 0,
                input_control: None,
                command_timeout: std::time::Duration::from_secs(1),
                pane_id: "%1".to_owned(),
                target: "%1".to_owned(),
            };
            for notification in [
                ControlNotification::Output(b"old".to_vec()),
                ControlNotification::ReplayBarrier(1),
                ControlNotification::Output(b"a".to_vec()),
                ControlNotification::Output(b"b".to_vec()),
                ControlNotification::LayoutChanged,
                ControlNotification::Output(vec![b'x'; MAX_OUTPUT_FRAME_BYTES - 1]),
                ControlNotification::Output(b"yy".to_vec()),
            ] {
                output
                    .push(notification)
                    .unwrap_or_else(|error| panic!("push: {error}"));
            }
            control
                .discard_until_barrier(1)
                .unwrap_or_else(|error| panic!("barrier: {error}"));
            let Some(ControlNotification::Output(first)) = control.notification(&cx).await else {
                panic!("expected output after the barrier");
            };
            assert_eq!(control.coalesce_output(first), b"ab");
            assert!(matches!(
                control.notification(&cx).await,
                Some(ControlNotification::LayoutChanged)
            ));
            let Some(ControlNotification::Output(large)) = control.notification(&cx).await else {
                panic!("expected large output");
            };
            assert_eq!(
                control.coalesce_output(large).len(),
                MAX_OUTPUT_FRAME_BYTES - 1
            );
            assert!(matches!(
                control.notification(&cx).await,
                Some(ControlNotification::Output(bytes)) if bytes == b"yy"
            ));
            assert_eq!(pending_output.load(std::sync::atomic::Ordering::Acquire), 0);
            assert!(control.discard_until_barrier(2).is_err());
            control.shutdown().await;
        });
    }

    #[test]
    fn viewer_output_queue_is_bounded_by_bytes_not_line_count() {
        let (output, _notifications, pending_bytes) = output_queue();
        // Far beyond the previous 32-notification queue.
        for _ in 0..4_096 {
            output
                .push(ControlNotification::Output(b"x".to_vec()))
                .unwrap_or_else(|error| panic!("push: {error}"));
        }
        assert!(
            pending_bytes.load(std::sync::atomic::Ordering::Acquire) < MAX_PENDING_OUTPUT_BYTES
        );
        assert!(matches!(
            output.push(ControlNotification::Output(vec![
                0;
                MAX_PENDING_OUTPUT_BYTES
            ])),
            Err(StreamError::Backpressure)
        ));
    }

    #[test]
    fn hello_warm_pause_and_resume_client_events_parse_cleanly() {
        let active: ClientEvent = serde_json::from_str(r#"{"type":"hello","cols":80,"rows":24}"#)
            .unwrap_or_else(|error| panic!("active hello: {error}"));
        assert!(matches!(
            active,
            ClientEvent::Hello {
                cols: 80,
                rows: 24,
                warm: false,
                flow: false
            }
        ));
        let warm: ClientEvent =
            serde_json::from_str(r#"{"type":"hello","cols":80,"rows":24,"warm":true}"#)
                .unwrap_or_else(|error| panic!("warm hello: {error}"));
        assert!(matches!(
            warm,
            ClientEvent::Hello {
                cols: 80,
                rows: 24,
                warm: true,
                flow: false
            }
        ));
        let flow_hello: ClientEvent =
            serde_json::from_str(r#"{"type":"hello","cols":80,"rows":24,"flow":true}"#)
                .unwrap_or_else(|error| panic!("flow hello: {error}"));
        assert!(matches!(
            flow_hello,
            ClientEvent::Hello {
                cols: 80,
                rows: 24,
                warm: false,
                flow: true
            }
        ));
        let flow_ack: ClientEvent = serde_json::from_str(r#"{"type":"flow","bytes":16384}"#)
            .unwrap_or_else(|error| panic!("flow ack: {error}"));
        assert!(matches!(flow_ack, ClientEvent::Flow { bytes: 16_384 }));
        let pause: ClientEvent = serde_json::from_str(r#"{"type":"pause"}"#)
            .unwrap_or_else(|error| panic!("pause event: {error}"));
        assert!(matches!(pause, ClientEvent::Pause));
        let resume: ClientEvent = serde_json::from_str(r#"{"type":"resume"}"#)
            .unwrap_or_else(|error| panic!("resume event: {error}"));
        assert!(matches!(resume, ClientEvent::Resume));
    }

    #[test]
    fn sync_output_tracker_detects_dec_2026_across_chunk_splits() {
        let mut tracker = SyncOutputTracker::default();
        assert_eq!(
            tracker.observe(b"a"),
            SyncObservation {
                in_sync: false,
                ended_sync: false
            }
        );
        // Split `\x1b[?2026h` across two chunks.
        assert_eq!(
            tracker.observe(b"body\x1b[?20"),
            SyncObservation {
                in_sync: false,
                ended_sync: false
            }
        );
        assert_eq!(
            tracker.observe(b"26hframe-data"),
            SyncObservation {
                in_sync: true,
                ended_sync: false
            }
        );
        // Split `\x1b[?2026l` across two chunks.
        assert_eq!(
            tracker.observe(b"more\x1b[?2"),
            SyncObservation {
                in_sync: true,
                ended_sync: false
            }
        );
        assert_eq!(
            tracker.observe(b"026l"),
            SyncObservation {
                in_sync: false,
                ended_sync: true
            }
        );
    }

    #[test]
    fn output_pacing_flushes_leading_edge_immediately_and_coalesces_bursts() {
        let t0 = asupersync::types::Time::from_millis(1_000);
        let plain = SyncObservation {
            in_sync: false,
            ended_sync: false,
        };
        // Leading edge after idle: 0ms latency even for >32B echoes.
        assert_eq!(
            super::decide_output_pace(t0, 256, plain, false, t0, None),
            super::OutputPaceAction::FlushNow
        );
        // Subsequent burst chunk within 8ms window defers until pace deadline.
        let next_pace = super::advance_pace_time(t0);
        let t1 = asupersync::types::Time::from_millis(1_002);
        assert_eq!(
            super::decide_output_pace(t1, 1024, plain, false, next_pace, None),
            super::OutputPaceAction::DeferUntil(next_pace)
        );
        // Large burst >= 64 KiB flushes immediately without waiting.
        assert_eq!(
            super::decide_output_pace(
                t1,
                super::BURST_FLUSH_THRESHOLD_BYTES,
                plain,
                false,
                next_pace,
                Some(next_pace)
            ),
            super::OutputPaceAction::FlushNow
        );
        // DEC ?2026h defers up to 16ms; ?2026l flushes immediately on idle
        // leading edge, while coalescing rapid ?2026h..l bursts within 8ms.
        let in_sync = SyncObservation {
            in_sync: true,
            ended_sync: false,
        };
        let ended_sync = SyncObservation {
            in_sync: false,
            ended_sync: true,
        };
        assert!(matches!(
            super::decide_output_pace(t0, 128, in_sync, false, t0, None),
            super::OutputPaceAction::DeferUntil(_)
        ));
        assert_eq!(
            super::decide_output_pace(t0, 128, ended_sync, false, t0, Some(next_pace)),
            super::OutputPaceAction::FlushNow
        );
        assert_eq!(
            super::decide_output_pace(t1, 128, ended_sync, false, next_pace, Some(next_pace)),
            super::OutputPaceAction::DeferUntil(next_pace)
        );
    }

    struct RecordingSink {
        messages: Vec<String>,
    }

    impl WsSink for RecordingSink {
        fn send_msg<'a>(
            &'a mut self,
            _cx: &'a Cx,
            message: Message,
        ) -> Pin<Box<dyn Future<Output = Result<(), StreamError>> + Send + 'a>> {
            Box::pin(async move {
                if let Message::Text(text) = message {
                    self.messages.push(text);
                }
                Ok(())
            })
        }
    }

    #[test]
    fn batch_acks_advance_sequence_strictly_by_one_for_coalesced_frames() {
        test_runtime().block_on(async {
            let cx = crate::current_cx();
            let mut sink = RecordingSink {
                messages: Vec::new(),
            };
            let view = super::TerminalControlView {
                schema: "termdeck.terminal-control.v1",
                pane_id: "pane-1".to_owned(),
                state: "controlled",
                controller_device_id: Some("dev-1".to_owned()),
                mine: true,
                epoch: Some(1),
                expires_at_unix_ms: Some(99_999),
                next_sequence: Some(13),
                indeterminate: false,
            };
            let frames = vec![
                (10, b"\x1b[<35;1;1M".to_vec()),
                (11, b"\x1b[<35;2;1M".to_vec()),
                (12, b"\x1b[<35;3;1M".to_vec()),
            ];
            send_batch_acks(&cx, &mut sink, &frames, &view)
                .await
                .unwrap_or_else(|error| panic!("batch acks: {error}"));
            assert_eq!(sink.messages.len(), 3);
            for (idx, expected_seq) in [10_u64, 11, 12].into_iter().enumerate() {
                let parsed: serde_json::Value = serde_json::from_str(&sink.messages[idx])
                    .unwrap_or_else(|error| panic!("parse ack: {error}"));
                assert_eq!(parsed["type"], "ack");
                assert_eq!(parsed["sequence"], expected_seq);
                assert_eq!(parsed["control"]["next_sequence"], expected_seq + 1);
            }
        });
    }

    struct PendingSink;
    impl WsSink for PendingSink {
        fn send_msg<'a>(
            &'a mut self,
            _cx: &'a Cx,
            _message: Message,
        ) -> Pin<Box<dyn Future<Output = Result<(), StreamError>> + Send + 'a>> {
            Box::pin(std::future::pending())
        }
    }

    #[test]
    fn revoked_session_aborts_blocked_websocket_write_within_one_second() {
        let rt = test_runtime();
        let handle = rt.handle();
        rt.block_on(async move {
            let cx = crate::current_cx();
            let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let revoked_flag = Arc::clone(&revoked);
            handle.spawn(async move {
                sleep(wall_now(), std::time::Duration::from_millis(50)).await;
                revoked_flag.store(true, std::sync::atomic::Ordering::Release);
            });
            let start = std::time::Instant::now();
            let mut sink = PendingSink;
            // Exercise the exact production 15s send timeout + 1s session check interval.
            let result = super::send_sink_message_checked(
                &cx,
                &mut sink,
                Message::Binary(Bytes::from(vec![b'x'; 1024])),
                || {
                    let is_revoked = revoked.load(std::sync::atomic::Ordering::Acquire);
                    async move {
                        if is_revoked {
                            Err(StreamError::SessionUnavailable)
                        } else {
                            Ok(())
                        }
                    }
                },
            )
            .await;
            let elapsed = start.elapsed();
            assert!(matches!(result, Err(StreamError::SessionUnavailable)));
            assert!(
                elapsed <= std::time::Duration::from_millis(1_250),
                "revocation took {elapsed:?} instead of <= 1s during backpressured send"
            );

            // When session stays valid, a stalled peer hits the send timeout cleanly as Backpressure.
            let bp_result = super::send_sink_message_with_intervals(
                &cx,
                &mut sink,
                Message::Binary(Bytes::from(vec![b'y'; 64])),
                std::time::Duration::from_millis(120),
                std::time::Duration::from_millis(40),
                || async { Ok(()) },
            )
            .await;
            assert!(matches!(bp_result, Err(StreamError::Backpressure)));
        });
    }

    #[test]
    fn sync_output_tracker_detects_alt_screen_across_chunk_splits() {
        let mut tracker = SyncOutputTracker::default();
        assert!(!tracker.in_alt_screen());
        // Split `\x1b[?1049h` across two chunks.
        tracker.observe(b"prompt\x1b[?10");
        assert!(!tracker.in_alt_screen());
        tracker.observe(b"49hframe");
        assert!(tracker.in_alt_screen());
        // `reset_sync` preserves tracked alternate-screen state.
        tracker.reset_sync();
        assert!(tracker.in_alt_screen());
        // Split `\x1b[?1049l` across two chunks.
        tracker.observe(b"bye\x1b[?104");
        assert!(tracker.in_alt_screen());
        tracker.observe(b"9lshell");
        assert!(!tracker.in_alt_screen());
        // Legacy `?47h`/`?47l` also tracked.
        tracker.observe(b"\x1b[?47h");
        assert!(tracker.in_alt_screen());
        tracker.observe(b"\x1b[?47l");
        assert!(!tracker.in_alt_screen());
    }

    #[test]
    fn adjust_flow_window_adapts_within_bounds() {
        let shrunk = super::adjust_flow_window(
            super::FLOW_INITIAL_WINDOW_BYTES,
            super::FLOW_TARGET_ACK_MS + 50,
        );
        assert_eq!(shrunk, super::FLOW_MIN_WINDOW_BYTES);

        let floor = super::adjust_flow_window(super::FLOW_MIN_WINDOW_BYTES, 500);
        assert_eq!(floor, super::FLOW_MIN_WINDOW_BYTES);

        let grown = super::adjust_flow_window(super::FLOW_INITIAL_WINDOW_BYTES, 4);
        assert!(grown > super::FLOW_INITIAL_WINDOW_BYTES);
        assert!(grown <= super::FLOW_MAX_WINDOW_BYTES);

        let ceiling = super::adjust_flow_window(super::FLOW_MAX_WINDOW_BYTES, 1);
        assert_eq!(ceiling, super::FLOW_MAX_WINDOW_BYTES);
    }

    #[test]
    fn build_visible_repaint_wraps_alt_screen_in_dec_2026_sync_frame() {
        let mut state = plain_state();
        state.alternate = true;
        state.mouse_all = true;
        state.mouse_sgr = true;
        let frame = super::build_visible_repaint(&state, 24, vec![b"ECHO:Q01".to_vec()])
            .unwrap_or_else(|error| panic!("visible repaint: {error}"));
        assert!(frame.starts_with(b"\x1b[?2026h"));
        assert!(frame.ends_with(b"\x1b[?2026l"));
        assert!(frame.windows(8).any(|w| w == b"\x1b[?1049h"));
        assert!(frame.windows(8).any(|w| w == b"ECHO:Q01"));
    }

    #[test]
    fn flow_stall_action_recovers_collapsed_and_stalled_buffers() {
        use super::{
            FLOW_INITIAL_WINDOW_BYTES, FLOW_STALL_TIMEOUT, FlowStallAction, FlowStallState,
            decide_flow_stall_action,
        };
        use std::time::Duration;

        // Drained control op with zero unacked bytes (oldest_unacked_elapsed = None)
        // must still trigger repaint instead of deadlocking forever.
        assert_eq!(
            decide_flow_stall_action(FlowStallState {
                flow_enabled: true,
                flow_collapsed: true,
                output_paused: false,
                has_pending_control_op: false,
                has_buffered_output: false,
                in_flight_output_bytes: 0,
                output_window_bytes: FLOW_INITIAL_WINDOW_BYTES,
                oldest_unacked_elapsed: None,
            }),
            FlowStallAction::RepaintCollapsed
        );

        // Collapsed past stall timeout triggers repaint.
        assert_eq!(
            decide_flow_stall_action(FlowStallState {
                flow_enabled: true,
                flow_collapsed: true,
                output_paused: false,
                has_pending_control_op: false,
                has_buffered_output: false,
                in_flight_output_bytes: FLOW_INITIAL_WINDOW_BYTES,
                output_window_bytes: FLOW_INITIAL_WINDOW_BYTES,
                oldest_unacked_elapsed: Some(FLOW_STALL_TIMEOUT),
            }),
            FlowStallAction::RepaintCollapsed
        );

        // Collapsed before stall timeout waits for browser flow ack.
        assert_eq!(
            decide_flow_stall_action(FlowStallState {
                flow_enabled: true,
                flow_collapsed: true,
                output_paused: false,
                has_pending_control_op: false,
                has_buffered_output: false,
                in_flight_output_bytes: FLOW_INITIAL_WINDOW_BYTES,
                output_window_bytes: FLOW_INITIAL_WINDOW_BYTES,
                oldest_unacked_elapsed: Some(Duration::from_millis(100)),
            }),
            FlowStallAction::None
        );

        // Non-collapsed buffered output stalled behind full window past timeout flushes.
        assert_eq!(
            decide_flow_stall_action(FlowStallState {
                flow_enabled: true,
                flow_collapsed: false,
                output_paused: false,
                has_pending_control_op: false,
                has_buffered_output: true,
                in_flight_output_bytes: FLOW_INITIAL_WINDOW_BYTES,
                output_window_bytes: FLOW_INITIAL_WINDOW_BYTES,
                oldest_unacked_elapsed: Some(FLOW_STALL_TIMEOUT),
            }),
            FlowStallAction::FlushStalledBuffer
        );

        // Paused background tab never repaints or flushes.
        assert_eq!(
            decide_flow_stall_action(FlowStallState {
                flow_enabled: true,
                flow_collapsed: true,
                output_paused: true,
                has_pending_control_op: false,
                has_buffered_output: true,
                in_flight_output_bytes: FLOW_INITIAL_WINDOW_BYTES,
                output_window_bytes: FLOW_INITIAL_WINDOW_BYTES,
                oldest_unacked_elapsed: None,
            }),
            FlowStallAction::None
        );
    }
}
