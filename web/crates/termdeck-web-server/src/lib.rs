#![forbid(unsafe_code)]

//! Bounded loopback HTTP vertical slice for the read-only t1000 mirror.
//!
//! The server always refuses non-loopback binds and never accepts terminal or
//! tmux mutation. Its original unauthenticated read-only mode remains available;
//! an explicit loopback-development authentication mode adds one-time pairing,
//! opaque device sessions, CSRF-protected session management, and protected
//! mirrored state routes.

mod auth_http;
mod clipboard_image;
mod machine_http;
mod output_journal;
mod staging_http;
mod tab_actions;
mod terminal_http;
mod terminal_stream;
mod tmux_runtime;

use asupersync::Cx;
use asupersync::bytes::Bytes;
use asupersync::http::compress::{
    ContentEncoding, make_compressor_with_output_limit, negotiate_encoding,
};
use asupersync::http::h1::listener::{Http1Listener, Http1ListenerConfig};
use asupersync::http::h1::server::{HostPolicy, Http1Config, Http1Response};
use asupersync::http::h1::types::{Request as Http1Request, Response as Http1RawResponse};
use asupersync::io::AsyncReadExt;
use asupersync::net::TcpListener;
use asupersync::process::{Command, Stdio};
use asupersync::runtime::{JoinHandle, RuntimeBuilder, RuntimeHandle, spawn_blocking};
use asupersync::service::Layer;
use asupersync::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use asupersync::time::{MissedTickBehavior, interval, sleep, timeout, wall_now};
use asupersync::web::extract::{FromRequest, Request};
use asupersync::web::websocket::WebSocketUpgrade;
use asupersync::web::{Handler, Response, Router, StatusCode, get, post};
use auth_http::{
    DEVICES_PATH, HeaderMap, HttpAuth, HttpAuthError, LOGIN_PATH, LOGOUT_PATH,
    MAX_AUTH_REQUEST_BYTES, PAIRING_PATH, SESSION_PATH, SETUP_PATH,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::pin::{Pin, pin};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tab_actions::{ExistingTabAction, TabActionError, TabActionService};
use termdeck_web_auth::{
    AuthError, AuthLimits, AuthStore, AuthenticatedDeviceId, AuthenticatedSession,
    MAX_OWNER_PASSWORD_BYTES, MIN_OWNER_PASSWORD_BYTES, OwnerPasswordStore, PasswordError,
    SessionContext,
};
use termdeck_web_core::{
    ControllerView, HostId, HostSnapshot, OwnerId, PaneSnapshot, PaneStatus, WindowSnapshot,
};
use terminal_http::{MAX_TERMINAL_INPUT_BYTES, TerminalError, TerminalKey, TerminalService};
use terminal_stream::{StreamPane, run_terminal_socket};
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use termdeck_web_state::{
    MAX_DATABASE_ROWS, ReadOnlyStateMirror, StateError, TmuxInventory, TmuxPaneState,
};

const MISDIRECTED_REQUEST: StatusCode = StatusCode::from_u16(421);
const MIN_COMPRESS_JSON_BYTES: usize = 1_024;

pub(crate) trait SemaphoreTryAcquireOwned {
    fn try_acquire_owned(self: &Arc<Self>) -> Option<OwnedSemaphorePermit>;
}

impl SemaphoreTryAcquireOwned for Semaphore {
    fn try_acquire_owned(self: &Arc<Self>) -> Option<OwnedSemaphorePermit> {
        OwnedSemaphorePermit::try_acquire_arc(self, 1).ok()
    }
}

#[derive(Default)]
struct ShutdownFlag {
    stopped: AtomicBool,
    notify: Notify,
}

impl ShutdownFlag {
    fn new() -> Self {
        Self::default()
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn trigger(&self) {
        self.stopped.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        if self.is_stopped() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_stopped() {
            return;
        }
        notified.await;
    }
}

pub(crate) fn current_cx() -> Cx {
    if let Some(cx) = Cx::current() {
        return cx;
    }
    if let Some(handle) = asupersync::runtime::Runtime::current_handle() {
        return handle.request_cx_with_budget(asupersync::types::Budget::INFINITE);
    }
    panic!("async operation invoked outside an asupersync runtime")
}

pub const DEFAULT_LISTEN: &str = "127.0.0.1:7391";
pub const DEFAULT_REFRESH_MS: u64 = 1_000;
pub const DEFAULT_MAX_STALE_MS: u64 = 30_000;
pub const DEFAULT_TMUX_TIMEOUT_MS: u64 = 750;
pub const DEFAULT_TAB_ACTION_TIMEOUT_MS: u64 = 120_000;
pub const MAX_TAB_ACTION_TIMEOUT_MS: u64 = 900_000;
pub const DEFAULT_MAX_CONNECTIONS: usize = 128;
pub const DEFAULT_INVITATION_TTL_MS: u64 = 10 * 60 * 1_000;
pub const DEFAULT_SESSION_TTL_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
pub const MAX_CONNECTIONS: usize = 1_024;
pub const MAX_PASSWORD_OPERATIONS: usize = 1;
pub const MAX_DEVICE_LABEL_BYTES: usize = 128;
pub const MAX_INVITATION_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;
pub const MAX_SESSION_TTL_MS: u64 = 180 * 24 * 60 * 60 * 1_000;
pub const MAX_RENDERED_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_TMUX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TMUX_ROWS: usize = MAX_DATABASE_ROWS * 4;
pub const MAX_FRONTEND_ASSET_BYTES: usize = 64 * 1024;
pub const MAX_TERMINAL_ASSET_BYTES: usize = 1024 * 1024;
pub const MAX_HTTP_REQUEST_BYTES: usize = MAX_TERMINAL_INPUT_BYTES + 1_024;
const AUTH_FENCE_ADVANCE_INTERVAL: Duration = Duration::from_secs(60);
const REFRESH_ACTIVE_WINDOW_MS: u64 = 15_000;
const REFRESH_IDLE_INTERVAL: Duration = Duration::from_secs(5);
const MIN_INTERACTIVE_TMUX_TIMEOUT: Duration = Duration::from_secs(8);
const TMUX_TIMEOUT_GRACE_MS: u64 = 10_000;

const FRONTEND_CSS_PATH: &str = "/_termdeck/assets/v9/app.css";
const FRONTEND_JS_PATH: &str = "/_termdeck/assets/v9/app.js";
const CLIENT_FILES_PATH: &str = "/_termdeck/assets/v8/client-files.js";
const ACCOUNTS_PATH: &str = "/_termdeck/assets/v8/accounts.js";
const WORKSPACE_UI_PATH: &str = "/_termdeck/assets/v8/workspace-ui.js";
const WINDOW_HOME_PATH: &str = "/_termdeck/assets/v8/window-home.js";
const CODEX_PALETTE_PATH: &str = "/_termdeck/assets/v8/codex-palette.js";
const TERMINAL_COPY_PATH: &str = "/_termdeck/assets/v8/terminal-copy.js";
const TERMINAL_SCROLL_PATH: &str = "/_termdeck/assets/v8/terminal-scroll.js";
const TERMINAL_SESSION_PATH: &str = "/_termdeck/assets/v11/terminal-session.js";
const TERMINAL_CSS_PATH: &str = "/_termdeck/assets/v8/terminal.css";
const TERMINAL_JS_PATH: &str = "/_termdeck/assets/v8/terminal.js";
const EXTERNAL_BASE_PATH: &str = "/t1000";
const ROOT_COOKIE_PATH: &str = "; Path=/;";
const EXTERNAL_COOKIE_PATH: &str = "; Path=/t1000;";
const FORWARDED_PREFIX_HEADER: &str = "x-forwarded-prefix";
const FORWARDED_PROTO_HEADER: &str = "x-forwarded-proto";
const FORWARDED_HOST_HEADER: &str = "x-forwarded-host";
const BASE_PATH_PLACEHOLDER: &str = "__TERMDECK_BASE_PATH__";
const APP_CSS: &[u8] = include_bytes!("../assets/app.css");
const APP_JS: &[u8] = include_bytes!("../assets/app.js");
const CLIENT_FILES_JS: &[u8] = include_bytes!("../assets/client-files.js");
const ACCOUNTS_JS: &[u8] = include_bytes!("../assets/accounts.js");
const WORKSPACE_UI_JS: &[u8] = include_bytes!("../assets/workspace-ui.js");
const WINDOW_HOME_JS: &[u8] = include_bytes!("../assets/window-home.js");
const CODEX_PALETTE_JS: &[u8] = include_bytes!("../assets/codex-palette.js");
const TERMINAL_COPY_JS: &[u8] = include_bytes!("../assets/terminal-copy.js");
const TERMINAL_SCROLL_JS: &[u8] = include_bytes!("../assets/terminal-scroll.js");
const TERMINAL_SESSION_JS: &[u8] = include_bytes!("../assets/terminal-session.js");
const TERMINAL_CSS: &[u8] = include_bytes!("../assets/terminal.css");
const TERMINAL_JS: &[u8] = include_bytes!("../assets/terminal.js");
const _: () = {
    assert!(APP_CSS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(APP_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(CLIENT_FILES_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(ACCOUNTS_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(WORKSPACE_UI_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(WINDOW_HOME_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(CODEX_PALETTE_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(TERMINAL_COPY_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(TERMINAL_SCROLL_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(TERMINAL_SESSION_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
    assert!(TERMINAL_CSS.len() <= MAX_TERMINAL_ASSET_BYTES);
    assert!(TERMINAL_JS.len() <= MAX_TERMINAL_ASSET_BYTES);
};
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self'; img-src 'none'; font-src 'none'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'; manifest-src 'none'; worker-src 'none'";
const USAGE: &str = "t1000 read-only web mirror\n\n\
Usage: termdeck-web-server [options]\n\n\
Options:\n\
  --db PATH                t1000 sessions.sqlite3 path\n\
  --listen IP:PORT         Loopback address (default 127.0.0.1:7391)\n\
  --refresh-ms N           Refresh interval, 250..60000\n\
  --max-stale-ms N         Maximum stale serving window, 1000..600000\n\
  --max-connections N      Concurrent request cap, 1..1024\n\
  --tmux PATH              tmux executable (default tmux)\n\
  --tmux-timeout-ms N      Read-only inventory timeout, 50..5000\n\
  --t1000 PATH             Fixed t1000 executable for authenticated tab actions\n\
  --tab-action-timeout-ms N\n\
                           Tab action timeout, 1000..900000\n\
  --host-id ID             Opaque local host identity\n\
  --owner-id ID            Opaque single-owner identity\n\
  --auth-dir PATH          Separate owner-only authentication directory\n\
  --allow-insecure-loopback-auth\n\
                           Explicitly permit auth cookies over loopback HTTP\n\
  --session-ttl-ms N       Device-session lifetime, 1000..15552000000\n\
  --invitation-ttl-ms N    Pairing-invitation lifetime, 1000..604800000\n\
  --create-invitation LABEL\n\
                           Create one local pairing invitation and exit\n\
  --set-password-stdin     Read and replace the local owner password from stdin and exit\n\
  -h, --help               Show this help\n\n\
Non-loopback listening remains refused. Authentication over plain HTTP is\n\
available only with the explicit loopback-development opt-in.\n";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct RequestBasePath(&'static str);

impl RequestBasePath {
    fn as_str(self) -> &'static str {
        self.0
    }

    fn prefixed(self, path: &str) -> String {
        debug_assert!(path.starts_with('/'));
        let mut output = String::with_capacity(self.0.len() + path.len());
        output.push_str(self.0);
        output.push_str(path);
        output
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    database_path: PathBuf,
    listen: SocketAddr,
    refresh_interval: Duration,
    max_stale: Duration,
    max_connections: usize,
    tmux_executable: PathBuf,
    tmux_timeout: Duration,
    t1000_executable: PathBuf,
    tab_action_timeout: Duration,
    host_id: HostId,
    owner_id: OwnerId,
    auth_directory: Option<PathBuf>,
    allow_insecure_loopback_auth: bool,
    session_ttl: Duration,
}

#[derive(Clone, Debug)]
pub struct InvitationConfig {
    auth_directory: PathBuf,
    host_id: HostId,
    owner_id: OwnerId,
    device_label: String,
    invitation_ttl: Duration,
}

#[derive(Clone, Debug)]
pub struct SetPasswordConfig {
    auth_directory: PathBuf,
    host_id: HostId,
    owner_id: OwnerId,
}

impl ServerConfig {
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<ConfigAction, ServerError> {
        let home = std::env::var_os("HOME").ok_or(ServerError::MissingHome)?;
        Self::parse_with_home(args, PathBuf::from(home))
    }

    fn parse_with_home(
        args: impl IntoIterator<Item = OsString>,
        home: PathBuf,
    ) -> Result<ConfigAction, ServerError> {
        let mut config = Self {
            database_path: home.join(".local/share/termdeck/sessions.sqlite3"),
            listen: parse_socket(DEFAULT_LISTEN)?,
            refresh_interval: Duration::from_millis(DEFAULT_REFRESH_MS),
            max_stale: Duration::from_millis(DEFAULT_MAX_STALE_MS),
            max_connections: DEFAULT_MAX_CONNECTIONS,
            tmux_executable: PathBuf::from("tmux"),
            tmux_timeout: Duration::from_millis(DEFAULT_TMUX_TIMEOUT_MS),
            t1000_executable: home.join(".local/bin/t1000"),
            tab_action_timeout: Duration::from_millis(DEFAULT_TAB_ACTION_TIMEOUT_MS),
            host_id: HostId::new("termdeck-local-host")?,
            owner_id: OwnerId::new("termdeck-local-owner")?,
            auth_directory: None,
            allow_insecure_loopback_auth: false,
            session_ttl: Duration::from_millis(DEFAULT_SESSION_TTL_MS),
        };
        let mut invitation_ttl = Duration::from_millis(DEFAULT_INVITATION_TTL_MS);
        let mut create_invitation_label: Option<String> = None;
        let mut set_password_stdin = false;
        let mut arguments = args.into_iter();
        while let Some(argument) = arguments.next() {
            let argument = argument
                .into_string()
                .map_err(|_| ServerError::NonUtf8Argument)?;
            match argument.as_str() {
                "-h" | "--help" => return Ok(ConfigAction::Help),
                "--db" => config.database_path = PathBuf::from(next_value(&mut arguments, "--db")?),
                "--listen" => {
                    config.listen = parse_socket(&next_value(&mut arguments, "--listen")?)?
                }
                "--refresh-ms" => {
                    let value =
                        parse_u64(&next_value(&mut arguments, "--refresh-ms")?, "--refresh-ms")?;
                    if !(250..=60_000).contains(&value) {
                        return Err(ServerError::InvalidRange("--refresh-ms", 250, 60_000));
                    }
                    config.refresh_interval = Duration::from_millis(value);
                }
                "--max-stale-ms" => {
                    let value = parse_u64(
                        &next_value(&mut arguments, "--max-stale-ms")?,
                        "--max-stale-ms",
                    )?;
                    if !(1_000..=600_000).contains(&value) {
                        return Err(ServerError::InvalidRange("--max-stale-ms", 1_000, 600_000));
                    }
                    config.max_stale = Duration::from_millis(value);
                }
                "--max-connections" => {
                    let value = parse_usize(
                        &next_value(&mut arguments, "--max-connections")?,
                        "--max-connections",
                    )?;
                    if value == 0 || value > MAX_CONNECTIONS {
                        return Err(ServerError::InvalidRange(
                            "--max-connections",
                            1,
                            u64::try_from(MAX_CONNECTIONS)
                                .map_err(|_| ServerError::NumericOverflow)?,
                        ));
                    }
                    config.max_connections = value;
                }
                "--tmux" => {
                    config.tmux_executable = PathBuf::from(next_value(&mut arguments, "--tmux")?);
                }
                "--tmux-timeout-ms" => {
                    let value = parse_u64(
                        &next_value(&mut arguments, "--tmux-timeout-ms")?,
                        "--tmux-timeout-ms",
                    )?;
                    if !(50..=5_000).contains(&value) {
                        return Err(ServerError::InvalidRange("--tmux-timeout-ms", 50, 5_000));
                    }
                    config.tmux_timeout = Duration::from_millis(value);
                }
                "--t1000" => {
                    config.t1000_executable = PathBuf::from(next_value(&mut arguments, "--t1000")?);
                }
                "--tab-action-timeout-ms" => {
                    let value = parse_u64(
                        &next_value(&mut arguments, "--tab-action-timeout-ms")?,
                        "--tab-action-timeout-ms",
                    )?;
                    if !(1_000..=MAX_TAB_ACTION_TIMEOUT_MS).contains(&value) {
                        return Err(ServerError::InvalidRange(
                            "--tab-action-timeout-ms",
                            1_000,
                            MAX_TAB_ACTION_TIMEOUT_MS,
                        ));
                    }
                    config.tab_action_timeout = Duration::from_millis(value);
                }
                "--host-id" => {
                    config.host_id = HostId::new(next_value(&mut arguments, "--host-id")?)?;
                }
                "--owner-id" => {
                    config.owner_id = OwnerId::new(next_value(&mut arguments, "--owner-id")?)?;
                }
                "--auth-dir" => {
                    config.auth_directory =
                        Some(PathBuf::from(next_value(&mut arguments, "--auth-dir")?));
                }
                "--allow-insecure-loopback-auth" => {
                    config.allow_insecure_loopback_auth = true;
                }
                "--session-ttl-ms" => {
                    let value = parse_u64(
                        &next_value(&mut arguments, "--session-ttl-ms")?,
                        "--session-ttl-ms",
                    )?;
                    if !(1_000..=MAX_SESSION_TTL_MS).contains(&value) {
                        return Err(ServerError::InvalidRange(
                            "--session-ttl-ms",
                            1_000,
                            MAX_SESSION_TTL_MS,
                        ));
                    }
                    config.session_ttl = Duration::from_millis(value);
                }
                "--invitation-ttl-ms" => {
                    let value = parse_u64(
                        &next_value(&mut arguments, "--invitation-ttl-ms")?,
                        "--invitation-ttl-ms",
                    )?;
                    if !(1_000..=MAX_INVITATION_TTL_MS).contains(&value) {
                        return Err(ServerError::InvalidRange(
                            "--invitation-ttl-ms",
                            1_000,
                            MAX_INVITATION_TTL_MS,
                        ));
                    }
                    invitation_ttl = Duration::from_millis(value);
                }
                "--create-invitation" => {
                    if create_invitation_label.is_some() {
                        return Err(ServerError::DuplicateArgument("--create-invitation"));
                    }
                    create_invitation_label =
                        Some(next_value(&mut arguments, "--create-invitation")?);
                }
                "--set-password-stdin" => {
                    if set_password_stdin {
                        return Err(ServerError::DuplicateArgument("--set-password-stdin"));
                    }
                    set_password_stdin = true;
                }
                _ => return Err(ServerError::UnknownArgument(argument)),
            }
        }
        if !config.listen.ip().is_loopback() {
            return Err(ServerError::NonLoopbackRequiresAuthentication(
                config.listen,
            ));
        }
        if config.max_stale < config.refresh_interval {
            return Err(ServerError::StaleWindowShorterThanRefresh);
        }
        if create_invitation_label.is_some() && set_password_stdin {
            return Err(ServerError::ConflictingArguments(
                "--create-invitation",
                "--set-password-stdin",
            ));
        }
        if let Some(device_label) = create_invitation_label {
            let auth_directory = config
                .auth_directory
                .ok_or(ServerError::AuthDirectoryRequired)?;
            return Ok(ConfigAction::CreateInvitation(InvitationConfig {
                auth_directory,
                host_id: config.host_id,
                owner_id: config.owner_id,
                device_label,
                invitation_ttl,
            }));
        }
        if set_password_stdin {
            let auth_directory = config
                .auth_directory
                .ok_or(ServerError::AuthDirectoryRequired)?;
            return Ok(ConfigAction::SetPassword(SetPasswordConfig {
                auth_directory,
                host_id: config.host_id,
                owner_id: config.owner_id,
            }));
        }
        match (&config.auth_directory, config.allow_insecure_loopback_auth) {
            (Some(_), false) => return Err(ServerError::InsecureLoopbackAuthRequiresOptIn),
            (None, true) => return Err(ServerError::AuthDirectoryRequired),
            _ => {}
        }
        Ok(ConfigAction::Run(config))
    }

    #[must_use]
    pub fn database_path(&self) -> &Path {
        &self.database_path
    }

    #[must_use]
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    #[must_use]
    pub fn authentication_enabled(&self) -> bool {
        self.auth_directory.is_some()
    }
}

pub enum ConfigAction {
    Run(ServerConfig),
    CreateInvitation(InvitationConfig),
    SetPassword(SetPasswordConfig),
    Help,
}

#[derive(Debug)]
pub enum ServerError {
    Auth(AuthError),
    Password(PasswordError),
    HttpAuth(HttpAuthError),
    Io(std::io::Error),
    State(StateError),
    TabAction(TabActionError),
    Json(serde_json::Error),
    Id(termdeck_web_core::IdError),
    AuthDirectoryRequired,
    CacheLockPoisoned,
    ConflictingArguments(&'static str, &'static str),
    DuplicateArgument(&'static str),
    InsecureLoopbackAuthRequiresOptIn,
    InvalidAuthDirectory(&'static str),
    MissingHome,
    NonUtf8Argument,
    MissingArgumentValue(&'static str),
    UnknownArgument(String),
    InvalidNumber { option: &'static str, value: String },
    InvalidRange(&'static str, u64, u64),
    InvalidSocket(String),
    NonLoopbackRequiresAuthentication(SocketAddr),
    StaleWindowShorterThanRefresh,
    NumericOverflow,
    MirrorLockPoisoned,
    ResponseTooLarge { actual: usize, maximum: usize },
    TmuxTimeout,
    TmuxFailed(String),
    TmuxOutputTooLarge(usize),
    Terminal(TerminalError),
    MalformedTmuxRow(String),
    TooManyTmuxRows(usize),
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(error) => write!(formatter, "web authentication store failed: {error}"),
            Self::Password(error) => write!(formatter, "owner password update failed: {error}"),
            Self::HttpAuth(error) => write!(formatter, "web authentication failed: {error}"),
            Self::Io(error) => write!(formatter, "web server I/O failed: {error}"),
            Self::State(error) => write!(formatter, "web state refresh failed: {error}"),
            Self::TabAction(error) => write!(formatter, "web tab action failed: {error}"),
            Self::Json(error) => write!(formatter, "web JSON rendering failed: {error}"),
            Self::Id(error) => write!(formatter, "web identity failed: {error}"),
            Self::AuthDirectoryRequired => {
                formatter.write_str("--auth-dir is required for this authentication action")
            }
            Self::CacheLockPoisoned => formatter.write_str("snapshot cache lock is poisoned"),
            Self::ConflictingArguments(first, second) => {
                write!(formatter, "conflicting arguments {first} and {second}")
            }
            Self::DuplicateArgument(option) => write!(formatter, "duplicate argument {option}"),
            Self::InsecureLoopbackAuthRequiresOptIn => formatter
                .write_str("loopback HTTP authentication requires --allow-insecure-loopback-auth"),
            Self::InvalidAuthDirectory(detail) => {
                write!(formatter, "invalid authentication directory: {detail}")
            }
            Self::MissingHome => formatter.write_str("HOME is unavailable"),
            Self::NonUtf8Argument => formatter.write_str("command-line argument is not UTF-8"),
            Self::MissingArgumentValue(option) => write!(formatter, "missing value for {option}"),
            Self::UnknownArgument(argument) => write!(formatter, "unknown argument {argument}"),
            Self::InvalidNumber { option, value } => {
                write!(formatter, "invalid numeric value for {option}: {value}")
            }
            Self::InvalidRange(option, minimum, maximum) => write!(
                formatter,
                "{option} must be between {minimum} and {maximum}"
            ),
            Self::InvalidSocket(value) => write!(formatter, "invalid listen address: {value}"),
            Self::NonLoopbackRequiresAuthentication(address) => write!(
                formatter,
                "non-loopback listen {address} remains refused until a secure authenticated origin is implemented"
            ),
            Self::StaleWindowShorterThanRefresh => {
                formatter.write_str("max stale window must not be shorter than refresh interval")
            }
            Self::NumericOverflow => formatter.write_str("numeric conversion overflow"),
            Self::MirrorLockPoisoned => formatter.write_str("state mirror lock is poisoned"),
            Self::ResponseTooLarge { actual, maximum } => write!(
                formatter,
                "rendered response is {actual} bytes; maximum is {maximum}"
            ),
            Self::TmuxTimeout => formatter.write_str("read-only tmux inventory timed out"),
            Self::TmuxFailed(detail) => {
                write!(formatter, "read-only tmux inventory failed: {detail}")
            }
            Self::TmuxOutputTooLarge(actual) => write!(
                formatter,
                "tmux inventory output is {actual} bytes; maximum is {MAX_TMUX_OUTPUT_BYTES}"
            ),
            Self::Terminal(error) => write!(formatter, "terminal operation failed: {error}"),
            Self::MalformedTmuxRow(row) => write!(formatter, "malformed tmux inventory row: {row}"),
            Self::TooManyTmuxRows(actual) => write!(
                formatter,
                "tmux inventory returned {actual} rows; maximum is {MAX_TMUX_ROWS}"
            ),
        }
    }
}

impl Error for ServerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Auth(error) => Some(error),
            Self::Password(error) => Some(error),
            Self::HttpAuth(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::State(error) => Some(error),
            Self::TabAction(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Terminal(error) => Some(error),
            _ => None,
        }
    }
}

impl From<AuthError> for ServerError {
    fn from(error: AuthError) -> Self {
        Self::Auth(error)
    }
}

impl From<PasswordError> for ServerError {
    fn from(error: PasswordError) -> Self {
        Self::Password(error)
    }
}

impl From<HttpAuthError> for ServerError {
    fn from(error: HttpAuthError) -> Self {
        Self::HttpAuth(error)
    }
}

impl From<std::io::Error> for ServerError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<StateError> for ServerError {
    fn from(error: StateError) -> Self {
        Self::State(error)
    }
}

impl From<TabActionError> for ServerError {
    fn from(error: TabActionError) -> Self {
        Self::TabAction(error)
    }
}

impl From<serde_json::Error> for ServerError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

impl From<termdeck_web_core::IdError> for ServerError {
    fn from(error: termdeck_web_core::IdError) -> Self {
        Self::Id(error)
    }
}

impl From<TerminalError> for ServerError {
    fn from(error: TerminalError) -> Self {
        Self::Terminal(error)
    }
}

#[derive(Clone)]
struct RefreshActivity {
    last_activity_unix_ms: Arc<AtomicU64>,
    active_streams: Arc<AtomicUsize>,
    wake: Arc<Notify>,
}

impl Default for RefreshActivity {
    fn default() -> Self {
        Self {
            last_activity_unix_ms: Arc::new(AtomicU64::new(unix_ms())),
            active_streams: Arc::new(AtomicUsize::new(0)),
            wake: Arc::new(Notify::new()),
        }
    }
}

impl RefreshActivity {
    fn touch(&self, now_unix_ms: u64) {
        let previous = self
            .last_activity_unix_ms
            .swap(now_unix_ms, Ordering::AcqRel);
        if now_unix_ms.saturating_sub(previous) >= REFRESH_ACTIVE_WINDOW_MS {
            self.wake.notify_one();
        }
    }

    fn interval_for(&self, now_unix_ms: u64, base: Duration) -> Duration {
        let recently_active = now_unix_ms
            .saturating_sub(self.last_activity_unix_ms.load(Ordering::Acquire))
            < REFRESH_ACTIVE_WINDOW_MS;
        if recently_active || self.active_streams.load(Ordering::Acquire) > 0 {
            base
        } else {
            base.max(REFRESH_IDLE_INTERVAL)
        }
    }

    fn enter_stream(&self) -> StreamActivityGuard {
        self.active_streams.fetch_add(1, Ordering::AcqRel);
        self.touch(unix_ms());
        StreamActivityGuard {
            activity: self.clone(),
        }
    }
}

struct StreamActivityGuard {
    activity: RefreshActivity,
}

impl Drop for StreamActivityGuard {
    fn drop(&mut self) {
        self.activity.active_streams.fetch_sub(1, Ordering::AcqRel);
        self.activity
            .last_activity_unix_ms
            .store(unix_ms(), Ordering::Release);
    }
}

#[derive(Clone)]
struct RefreshEngine {
    mirror: Arc<Mutex<ReadOnlyStateMirror>>,
    cache: SnapshotCache,
    tmux_executable: PathBuf,
    tmux_timeout: Duration,
    recovery_context: Option<RecoveryContextRefresh>,
    refresh_lock: Arc<Semaphore>,
    activity: RefreshActivity,
}

/// Optional observation inside the existing mirror refresh lifecycle. The CLI
/// verifies the owning manifest and all native source pins before its shared CAS.
#[derive(Clone)]
struct RecoveryContextRefresh {
    executable: PathBuf,
    database: PathBuf,
    cursor: Arc<AtomicUsize>,
    command_timeout: Duration,
}

impl RecoveryContextRefresh {
    fn configured(
        config: &ServerConfig,
        manifest: Option<OsString>,
        digest: Option<OsString>,
    ) -> Option<Self> {
        let manifest = manifest?;
        let digest = digest?.into_string().ok()?;
        if !Path::new(&manifest).is_absolute()
            || digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return None;
        }
        Some(Self {
            executable: config.t1000_executable.clone(),
            database: config.database_path.clone(),
            cursor: Arc::new(AtomicUsize::new(0)),
            command_timeout: Duration::from_secs(5),
        })
    }

    async fn observe(&self) -> Result<(), &'static str> {
        let cx = current_cx();
        let mut child = Command::new(&self.executable)
            .arg("observe-recovery-context")
            .arg("--db")
            .arg(&self.database)
            .arg("--cursor")
            .arg(self.cursor.load(Ordering::Relaxed).to_string())
            .arg("--limit")
            .arg("1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "observer spawn failed")?;
        let mut output = child.stdout().ok_or("observer output unavailable")?;
        let result = timeout(wall_now(), self.command_timeout, async {
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4097];
            loop {
                let n = output
                    .read(&mut chunk)
                    .await
                    .map_err(|_| "observer output failed")?;
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&chunk[..n]);
                if bytes.len() > 4096 {
                    return Err("observer output exceeded bound");
                }
            }
            if !child
                .wait_async(&cx)
                .await
                .map_err(|_| "observer wait failed")?
                .success()
            {
                return Err("observer unavailable");
            }
            let value: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| "observer output malformed")?;
            if value.get("schema_version").and_then(|v| v.as_str())
                != Some("termdeck.recovery-context-refresh.v1")
                || value.get("enabled").and_then(|v| v.as_bool()) != Some(true)
                || value
                    .get("selected")
                    .and_then(|v| v.as_u64())
                    .is_none_or(|v| v > 1)
                || value
                    .get("updated")
                    .and_then(|v| v.as_u64())
                    .is_none_or(|v| v > 1)
            {
                return Err("observer output invalid");
            }
            let cursor = value
                .get("next_cursor")
                .and_then(|v| v.as_u64())
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("observer cursor invalid")?;
            self.cursor.store(cursor, Ordering::Relaxed);
            Ok(())
        })
        .await
        .map_err(|_| "observer deadline exceeded");
        match result {
            Ok(Ok(())) => Ok(()),
            failure => {
                let _signal = child.start_kill();
                let _reaped = timeout(
                    wall_now(),
                    Duration::from_millis(200),
                    child.wait_async(&cx),
                )
                .await;
                failure.and_then(|value| value)
            }
        }
    }

    fn refresh_tick(&self, job: &mut Option<JoinHandle<()>>, runtime: &RuntimeHandle) {
        if job.as_ref().is_some_and(JoinHandle::is_finished) {
            *job = None;
        }
        if job.is_none() {
            let capture = self.clone();
            *job = Some(runtime.spawn(async move {
                if capture.observe().await.is_err() {
                    eprintln!("t1000 native recovery context observation unavailable");
                }
            }));
        }
    }
}

impl RefreshEngine {
    async fn refresh(&self) -> Result<(), ServerError> {
        let cx = current_cx();
        let _guard = OwnedSemaphorePermit::acquire(Arc::clone(&self.refresh_lock), &cx, 1)
            .await
            .map_err(|_| ServerError::CacheLockPoisoned)?;
        let now_ms = unix_ms();
        let (inventory, tmux_warning) =
            match load_tmux_inventory(&self.tmux_executable, self.tmux_timeout).await {
                Ok(value) => {
                    self.cache.record_inventory(value.clone(), now_ms);
                    (value, None)
                }
                Err(ServerError::TmuxTimeout) => {
                    if let Some(previous) =
                        self.cache.recent_inventory(now_ms, TMUX_TIMEOUT_GRACE_MS)
                    {
                        (previous, None)
                    } else {
                        (
                            TmuxInventory::unavailable(),
                            Some(ServerError::TmuxTimeout.to_string()),
                        )
                    }
                }
                Err(error) => {
                    self.cache.clear_inventory();
                    (TmuxInventory::unavailable(), Some(error.to_string()))
                }
            };
        let generated_at = unix_ms();
        let mirror = Arc::clone(&self.mirror);
        let previous = self.cache.current_signature();
        let publication = spawn_blocking(move || {
            let snapshot = mirror
                .lock()
                .map_err(|_| ServerError::MirrorLockPoisoned)?
                .load(&inventory, generated_at)?;
            if let Some((previous_revision, previous_warning)) = previous {
                if previous_revision == snapshot.revision() && previous_warning == tmux_warning {
                    return Ok(None);
                }
            }
            RenderedSnapshot::new(snapshot, tmux_warning).map(Some)
        })
        .await?;
        if let Some(publication) = publication {
            self.cache.publish(publication)?;
        } else {
            self.cache.clear_error()?;
        }
        Ok(())
    }

    async fn run_periodic(
        self,
        refresh_interval: Duration,
        runtime: RuntimeHandle,
        shutdown: Arc<ShutdownFlag>,
    ) {
        let mut observation_job: Option<JoinHandle<()>> = None;
        while !shutdown.is_stopped() {
            let delay = self.activity.interval_for(unix_ms(), refresh_interval);
            let mut timer = pin!(sleep(wall_now(), delay));
            let mut wake = pin!(self.activity.wake.notified());
            let mut stop = pin!(shutdown.wait());
            let should_stop = std::future::poll_fn(|cx| {
                if shutdown.is_stopped() || stop.as_mut().poll(cx).is_ready() {
                    Poll::Ready(true)
                } else if timer.as_mut().poll(cx).is_ready() || wake.as_mut().poll(cx).is_ready() {
                    Poll::Ready(false)
                } else {
                    Poll::Pending
                }
            })
            .await;
            if should_stop || shutdown.is_stopped() {
                break;
            }
            if let Some(capture) = &self.recovery_context {
                capture.refresh_tick(&mut observation_job, &runtime);
            }
            if let Err(error) = self.refresh().await {
                match self.cache.record_error(error.to_string(), unix_ms()) {
                    Ok(true) => eprintln!("t1000 web refresh failed: {error}"),
                    Ok(false) => {}
                    Err(cache_error) => eprintln!(
                        "t1000 web refresh failed: {error}; cache update failed: {cache_error}"
                    ),
                }
            }
        }
    }
}

/// Advances the authentication store's time fence on a fixed interval.
///
/// The request path only reads the fence, so this task is what keeps the
/// persisted fence moving forward when no request traffic arrives.
async fn advance_auth_time_fence(
    auth: Arc<HttpAuth>,
    period: Duration,
    shutdown: Arc<ShutdownFlag>,
) {
    let cx = current_cx();
    let mut ticker = interval(wall_now(), period);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let _ = ticker.tick_async(&cx).await;
    while !shutdown.is_stopped() {
        let mut tick = pin!(ticker.tick_async(&cx));
        let mut stop = pin!(shutdown.wait());
        let continue_loop = std::future::poll_fn(|poll_cx| {
            if shutdown.is_stopped() || stop.as_mut().poll(poll_cx).is_ready() {
                Poll::Ready(false)
            } else if let Poll::Ready(outcome) = tick.as_mut().poll(poll_cx) {
                Poll::Ready(outcome.is_ok())
            } else {
                Poll::Pending
            }
        })
        .await;
        if !continue_loop || shutdown.is_stopped() {
            break;
        }
        let auth = Arc::clone(&auth);
        if let Err(error) = spawn_blocking(move || auth.advance_time_fence(unix_ms())).await {
            eprintln!("t1000 authentication time fence advance failed: {error}");
        }
    }
}

#[derive(Clone)]
struct SnapshotCache {
    inner: Arc<RwLock<CacheInner>>,
    max_stale_ms: u64,
}

#[derive(Default)]
struct CacheInner {
    current: Option<Arc<RenderedSnapshot>>,
    last_error: Option<CacheFailure>,
    last_inventory: Option<(TmuxInventory, u64)>,
}

struct CacheFailure {
    message: String,
    at_unix_ms: u64,
}

#[derive(Clone)]
enum CacheAvailability {
    Ready(Arc<RenderedSnapshot>),
    Degraded {
        snapshot: Arc<RenderedSnapshot>,
        error: Arc<str>,
    },
    Expired,
    Unavailable,
}

impl SnapshotCache {
    fn new(max_stale: Duration) -> Result<Self, ServerError> {
        Ok(Self {
            inner: Arc::new(RwLock::new(CacheInner::default())),
            max_stale_ms: duration_ms(max_stale)?,
        })
    }

    fn publish(&self, snapshot: RenderedSnapshot) -> Result<(), ServerError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| ServerError::CacheLockPoisoned)?;
        guard.current = Some(Arc::new(snapshot));
        guard.last_error = None;
        Ok(())
    }

    fn clear_error(&self) -> Result<(), ServerError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| ServerError::CacheLockPoisoned)?;
        guard.last_error = None;
        Ok(())
    }

    fn record_inventory(&self, inventory: TmuxInventory, at_unix_ms: u64) {
        if let Ok(mut guard) = self.inner.write() {
            guard.last_inventory = Some((inventory, at_unix_ms));
        }
    }

    fn recent_inventory(&self, now_unix_ms: u64, max_age_ms: u64) -> Option<TmuxInventory> {
        let guard = self.inner.read().ok()?;
        let (inventory, at_unix_ms) = guard.last_inventory.as_ref()?;
        (now_unix_ms.saturating_sub(*at_unix_ms) <= max_age_ms).then(|| inventory.clone())
    }

    fn clear_inventory(&self) {
        if let Ok(mut guard) = self.inner.write() {
            guard.last_inventory = None;
        }
    }

    fn current_signature(&self) -> Option<(u64, Option<String>)> {
        let Ok(guard) = self.inner.read() else {
            return None;
        };
        guard
            .current
            .as_ref()
            .map(|rendered| (rendered.snapshot.revision(), rendered.tmux_warning.clone()))
    }

    fn record_error(&self, message: String, at_unix_ms: u64) -> Result<bool, ServerError> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| ServerError::CacheLockPoisoned)?;
        let first_failure = guard.last_error.is_none();
        let first_failure_at = guard
            .last_error
            .as_ref()
            .map_or(at_unix_ms, |failure| failure.at_unix_ms);
        guard.last_error = Some(CacheFailure {
            message,
            at_unix_ms: first_failure_at,
        });
        Ok(first_failure)
    }

    fn availability(&self, now_unix_ms: u64) -> CacheAvailability {
        let Ok(guard) = self.inner.read() else {
            return CacheAvailability::Unavailable;
        };
        let Some(snapshot) = guard.current.as_ref().cloned() else {
            return CacheAvailability::Unavailable;
        };
        let Some(error) = guard.last_error.as_ref() else {
            return CacheAvailability::Ready(snapshot);
        };
        let age = now_unix_ms.saturating_sub(error.at_unix_ms);
        if age > self.max_stale_ms {
            CacheAvailability::Expired
        } else {
            CacheAvailability::Degraded {
                snapshot,
                error: Arc::<str>::from(error.message.as_str()),
            }
        }
    }

    fn readiness(&self, now_unix_ms: u64) -> (&'static str, StatusCode) {
        match self.availability(now_unix_ms) {
            CacheAvailability::Ready(_) => ("ready", StatusCode::OK),
            CacheAvailability::Degraded { .. } => ("degraded", StatusCode::SERVICE_UNAVAILABLE),
            CacheAvailability::Expired => ("stale-expired", StatusCode::SERVICE_UNAVAILABLE),
            CacheAvailability::Unavailable => ("unavailable", StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    #[cfg(test)]
    fn last_error_time(&self) -> Option<u64> {
        let Ok(guard) = self.inner.read() else {
            return None;
        };
        guard.last_error.as_ref().map(|error| error.at_unix_ms)
    }
}

fn compress_bytes(encoding: ContentEncoding, bytes: &[u8]) -> Option<Bytes> {
    let mut compressor = make_compressor_with_output_limit(encoding, Some(bytes.len()))?;
    let mut out = Vec::with_capacity(bytes.len() / 2);
    compressor.compress(bytes, &mut out).ok()?;
    compressor.finish(&mut out).ok()?;
    (out.len() < bytes.len()).then(|| Bytes::from(out))
}

struct RenderedSnapshot {
    snapshot: Arc<HostSnapshot>,
    tmux_warning: Option<String>,
    full_json: Bytes,
    full_json_gzip: Option<Bytes>,
    full_etag_str: String,
    homepage_html: Bytes,
    windows: BTreeMap<String, RenderedWindow>,
}

struct RenderedWindow {
    html: Bytes,
    json: Bytes,
    json_gzip: Option<Bytes>,
    etag_str: String,
}

fn json_etag(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("\"{hex}\"")
}

impl RenderedSnapshot {
    fn new(snapshot: HostSnapshot, tmux_warning: Option<String>) -> Result<Self, ServerError> {
        let snapshot = Arc::new(snapshot);
        let full_json = serde_json::to_vec(&host_dto(snapshot.as_ref()))?;
        ensure_response_bound(full_json.len())?;
        let full_etag_str = json_etag(&full_json);
        let full_json_gzip = (full_json.len() >= MIN_COMPRESS_JSON_BYTES)
            .then(|| compress_bytes(ContentEncoding::Gzip, &full_json))
            .flatten();
        let homepage_html = render_homepage(snapshot.as_ref(), tmux_warning.as_deref())?;
        let mut windows = BTreeMap::new();
        for window in snapshot.windows() {
            let json = serde_json::to_vec(&WindowEnvelopeDto {
                schema: "termdeck.window-snapshot.v1",
                revision: snapshot.revision(),
                revision_text: snapshot.revision().to_string(),
                generated_at_unix_ms: snapshot.generated_at_unix_ms(),
                window: window_dto(window),
            })?;
            ensure_response_bound(json.len())?;
            let etag_str = json_etag(&json);
            let json_gzip = (json.len() >= MIN_COMPRESS_JSON_BYTES)
                .then(|| compress_bytes(ContentEncoding::Gzip, &json))
                .flatten();
            let html = render_window_page(snapshot.as_ref(), window, tmux_warning.as_deref())?;
            windows.insert(
                window.route().slug().to_owned(),
                RenderedWindow {
                    html: Bytes::from(html),
                    json: Bytes::from(json),
                    json_gzip,
                    etag_str,
                },
            );
        }
        Ok(Self {
            snapshot,
            tmux_warning,
            full_json: Bytes::from(full_json),
            full_json_gzip,
            full_etag_str,
            homepage_html: Bytes::from(homepage_html),
            windows,
        })
    }
}

#[derive(Clone)]
struct AppState {
    cache: SnapshotCache,
    request_slots: Arc<Semaphore>,
    password_slots: Arc<Semaphore>,
    auth: Option<Arc<HttpAuth>>,
    terminal: Option<Arc<TerminalService>>,
    tab_actions: Option<Arc<TabActionService>>,
    refresh: Option<RefreshEngine>,
    activity: RefreshActivity,
    runtime: Option<RuntimeHandle>,
}

#[derive(Serialize)]
struct InvitationOutput<'a> {
    schema: &'static str,
    invitation_id: &'a str,
    invitation_secret: &'a str,
    expires_at_unix_ms: u64,
}

#[derive(Serialize)]
struct PasswordUpdateOutput {
    schema: &'static str,
    ok: bool,
}

pub fn run_from_env() -> Result<(), ServerError> {
    match ServerConfig::parse(std::env::args_os().skip(1))? {
        ConfigAction::Help => {
            println!("{USAGE}");
            Ok(())
        }
        ConfigAction::CreateInvitation(config) => create_pairing_invitation(config),
        ConfigAction::SetPassword(config) => set_owner_password_from_stdin(config),
        ConfigAction::Run(config) => {
            pin_server_memory();
            let workers = std::thread::available_parallelism()
                .map(|count| count.get().clamp(4, 8))
                .unwrap_or(4);
            let runtime = RuntimeBuilder::low_latency()
                .worker_threads(workers)
                .build()
                .map_err(|error| ServerError::Io(std::io::Error::other(error.to_string())))?;
            let handle = runtime.handle();
            runtime.block_on(serve_with_handle(config, handle))
        }
    }
}

const MIN_MCL_FUTURE_MEMLOCK_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[cfg(any(target_os = "linux", test))]
fn parse_memlock_allows_future(limits_text: &str) -> bool {
    const PREFIX: &str = "Max locked memory";
    for line in limits_text.lines() {
        let Some(rest) = line.strip_prefix(PREFIX) else {
            continue;
        };
        let Some(soft_limit) = rest.split_whitespace().next() else {
            return false;
        };
        if soft_limit == "unlimited" {
            return true;
        }
        return soft_limit
            .parse::<u64>()
            .is_ok_and(|bytes| bytes >= MIN_MCL_FUTURE_MEMLOCK_BYTES);
    }
    false
}

fn pin_server_memory() {
    let _ = (
        app_css_asset(),
        app_js_asset(),
        client_files_asset(),
        accounts_asset(),
        workspace_ui_asset(),
        window_home_asset(),
        codex_palette_asset(),
        terminal_copy_asset(),
        terminal_scroll_asset(),
        terminal_session_asset(),
        terminal_css_asset(),
        terminal_js_asset(),
    );
    #[cfg(target_os = "linux")]
    {
        use rustix::mm::{MlockAllFlags, mlockall};
        // Only enable MCL_FUTURE when RLIMIT_MEMLOCK is unlimited or at least
        // MemoryMax (4 GiB). When systemd user manager caps RLIMIT_MEMLOCK
        // (e.g., 64 MiB), mlockall(CURRENT | FUTURE | ONFAULT) succeeds at
        // startup while VmSize is small and then causes fatal ENOMEM aborts as
        // soon as Tokio thread stacks and WS buffers cross the 64 MiB ceiling.
        // Cgroup MemoryMin=1G + MemorySwapMax=0 still keeps working pages in RAM.
        let allow_future = fs::read_to_string("/proc/self/limits")
            .ok()
            .is_some_and(|limits| parse_memlock_allows_future(&limits));
        if !allow_future
            || mlockall(MlockAllFlags::CURRENT | MlockAllFlags::FUTURE | MlockAllFlags::ONFAULT)
                .is_err()
        {
            let _ = mlockall(MlockAllFlags::CURRENT | MlockAllFlags::ONFAULT);
        }
    }
}

fn create_pairing_invitation(config: InvitationConfig) -> Result<(), ServerError> {
    ensure_auth_directory(&config.auth_directory)?;
    let now_ms = unix_ms();
    let store = AuthStore::open_or_create(
        &config.auth_directory,
        config.host_id,
        config.owner_id,
        now_ms,
        AuthLimits::default(),
    )?;
    let invitation = store.create_invitation(
        config.device_label.as_str(),
        now_ms,
        duration_ms(config.invitation_ttl)?,
    )?;
    let output = InvitationOutput {
        schema: "termdeck.pairing-invitation.v1",
        invitation_id: invitation.invitation_id().as_str(),
        invitation_secret: invitation.secret().expose_secret(),
        expires_at_unix_ms: invitation.expires_at_ms(),
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

fn set_owner_password_from_stdin(config: SetPasswordConfig) -> Result<(), ServerError> {
    set_owner_password_from_reader(config, std::io::stdin().lock())?;
    let output = PasswordUpdateOutput {
        schema: "termdeck.owner-password.v1",
        ok: true,
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

fn set_owner_password_from_reader(
    config: SetPasswordConfig,
    reader: impl std::io::Read,
) -> Result<(), ServerError> {
    use std::io::Read as _;
    let mut raw = Zeroizing::new(Vec::new());
    let limit =
        u64::try_from(MAX_OWNER_PASSWORD_BYTES + 3).map_err(|_| ServerError::NumericOverflow)?;
    reader.take(limit).read_to_end(&mut raw)?;
    if raw.len() > MAX_OWNER_PASSWORD_BYTES + 2 {
        return Err(ServerError::Password(PasswordError::InvalidPassword));
    }
    let text = String::from_utf8(std::mem::take(&mut *raw))
        .map_err(|_| ServerError::Password(PasswordError::InvalidPassword))?;
    let mut password = Zeroizing::new(text);
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    ensure_auth_directory(&config.auth_directory)?;
    let now_ms = unix_ms();
    let _auth_store = AuthStore::open_or_create(
        &config.auth_directory,
        config.host_id.clone(),
        config.owner_id.clone(),
        now_ms,
        AuthLimits::default(),
    )?;
    let password_store =
        OwnerPasswordStore::new(&config.auth_directory, config.host_id, config.owner_id)?;
    password_store.replace_password(password.as_str(), now_ms)?;
    Ok(())
}

pub async fn serve(config: ServerConfig) -> Result<(), ServerError> {
    let runtime = RuntimeBuilder::low_latency()
        .worker_threads(4)
        .build()
        .map_err(|error| ServerError::Io(std::io::Error::other(error.to_string())))?;
    serve_with_handle(config, runtime.handle()).await
}

async fn serve_with_handle(
    config: ServerConfig,
    runtime_handle: RuntimeHandle,
) -> Result<(), ServerError> {
    tmux_runtime::initialize()?;
    if !config.listen.ip().is_loopback() {
        return Err(ServerError::NonLoopbackRequiresAuthentication(
            config.listen,
        ));
    }
    let mirror = ReadOnlyStateMirror::new(
        &config.database_path,
        config.host_id.clone(),
        config.owner_id.clone(),
    )?;
    let auth = match config.auth_directory.as_ref() {
        Some(auth_directory) => {
            if !config.allow_insecure_loopback_auth {
                return Err(ServerError::InsecureLoopbackAuthRequiresOptIn);
            }
            ensure_auth_directory(auth_directory)?;
            let store = AuthStore::open_or_create(
                auth_directory,
                config.host_id.clone(),
                config.owner_id.clone(),
                unix_ms(),
                AuthLimits::default(),
            )?;
            Some(Arc::new(HttpAuth::new(
                store,
                duration_ms(config.session_ttl)?,
                false,
            )?))
        }
        None => None,
    };
    let terminal = if auth.is_some() {
        let state_root = config
            .database_path
            .parent()
            .ok_or_else(|| std::io::Error::other("database parent missing"))?;
        Some(Arc::new(
            TerminalService::new(
                config.owner_id.clone(),
                config.tmux_executable.clone(),
                config.tmux_timeout.max(MIN_INTERACTIVE_TMUX_TIMEOUT),
            )?
            .with_output_journal(state_root.join("durability"))
            .with_clipboard_images(state_root.join("clipboard-images")),
        ))
    } else {
        None
    };
    let tab_actions = if auth.is_some() {
        Some(Arc::new(TabActionService::new(
            config.t1000_executable.clone(),
            config.database_path.clone(),
            config.tab_action_timeout,
        )?))
    } else {
        None
    };
    let cache = SnapshotCache::new(config.max_stale)?;
    let activity = RefreshActivity::default();
    let engine = RefreshEngine {
        mirror: Arc::new(Mutex::new(mirror)),
        cache: cache.clone(),
        tmux_executable: config.tmux_executable.clone(),
        tmux_timeout: config.tmux_timeout,
        recovery_context: RecoveryContextRefresh::configured(
            &config,
            std::env::var_os("TERMDECK_NATIVE_CONTEXT_CONFIG"),
            std::env::var_os("TERMDECK_NATIVE_CONTEXT_CONFIG_SHA256"),
        ),
        refresh_lock: Arc::new(Semaphore::new(1)),
        activity: activity.clone(),
    };
    engine.refresh().await?;
    pin_server_memory();
    let fence_auth = auth.clone();
    let state = AppState {
        cache,
        request_slots: Arc::new(Semaphore::new(config.max_connections)),
        password_slots: Arc::new(Semaphore::new(MAX_PASSWORD_OPERATIONS)),
        auth,
        terminal,
        tab_actions,
        refresh: Some(engine.clone()),
        activity,
        runtime: Some(runtime_handle.clone()),
    };
    let application = build_router(state);
    let std_listener = std::net::TcpListener::bind(config.listen)?;
    std_listener.set_nonblocking(true)?;
    #[cfg(target_os = "linux")]
    {
        // Linux inherits TCP_NODELAY from the listening socket onto every
        // accepted socket so WebSocket echo/ack frames never wait on Nagle.
        if let Err(error) = rustix::net::sockopt::set_tcp_nodelay(&std_listener, true) {
            eprintln!("could not enable TCP_NODELAY: {error}");
        }
    }
    let local_addr = std_listener.local_addr()?;
    let listener = TcpListener::from_std(std_listener)?;
    println!("t1000 read-only web mirror listening on http://{local_addr}");
    let bg_shutdown = Arc::new(ShutdownFlag::new());
    let refresher_runtime = runtime_handle.clone();
    let refresher = runtime_handle.spawn(engine.run_periodic(
        config.refresh_interval,
        refresher_runtime,
        Arc::clone(&bg_shutdown),
    ));
    let fence_advancer = fence_auth.map(|auth| {
        runtime_handle.spawn(advance_auth_time_fence(
            auth,
            AUTH_FENCE_ADVANCE_INTERVAL,
            Arc::clone(&bg_shutdown),
        ))
    });
    let inner_handler = application.into_http1_handler();
    let wire_handler = move |request: Http1Request| {
        let inner = inner_handler.clone();
        async move {
            if let Some(rejection) = reject_duplicate_wire_headers(&request.headers) {
                return Http1Response::new(rejection);
            }
            inner(request).await
        }
    };
    let listener_config = Http1ListenerConfig::default()
        .http_config(
            Http1Config::default()
                .host_policy(HostPolicy::AllowAll)
                .max_body_size(2 * 1024 * 1024)
                .max_requests(None),
        )
        .max_connections(Some(config.max_connections))
        .drain_timeout(Duration::from_secs(5))
        .hard_drain_timeout(Duration::from_secs(10));
    let http_listener =
        Http1Listener::from_listener_upgradeable(listener, wire_handler, listener_config);
    let shutdown_signal_handle = http_listener.shutdown_signal();
    let signal_stop = Arc::clone(&bg_shutdown);
    let _shutdown_task = runtime_handle.spawn(async move {
        let mut sig = pin!(wait_for_shutdown_signal());
        let mut stop = pin!(signal_stop.wait());
        let triggered = std::future::poll_fn(|cx| {
            if signal_stop.is_stopped() || stop.as_mut().poll(cx).is_ready() {
                Poll::Ready(false)
            } else if sig.as_mut().poll(cx).is_ready() {
                Poll::Ready(true)
            } else {
                Poll::Pending
            }
        })
        .await;
        if triggered {
            let _ = shutdown_signal_handle.begin_drain(Duration::from_secs(5));
        }
    });
    let result = http_listener.run(&runtime_handle).await;
    bg_shutdown.trigger();
    let _ = timeout(wall_now(), Duration::from_secs(2), refresher).await;
    if let Some(advancer) = fence_advancer {
        let _ = timeout(wall_now(), Duration::from_secs(2), advancer).await;
    }
    result.map(|_| ()).map_err(ServerError::Io)
}

fn reject_duplicate_wire_headers(headers: &[(String, String)]) -> Option<Http1RawResponse> {
    let count_of = |target: &str| {
        headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case(target))
            .count()
    };
    let (status, reason, body) = if count_of(FORWARDED_PREFIX_HEADER) > 1 {
        (
            400,
            "Bad Request",
            b"{\"error\":\"invalid-request\"}\n".as_slice(),
        )
    } else if count_of("host") > 1 || count_of("origin") > 1 {
        (
            421,
            "Misdirected Request",
            b"request authority is not allowed\n".as_slice(),
        )
    } else if count_of(auth_http::CSRF_HEADER_NAME) > 1
        || count_of(machine_http::MACHINE_HEADER) > 1
        || count_of(FORWARDED_PROTO_HEADER) > 1
        || count_of(FORWARDED_HOST_HEADER) > 1
    {
        (
            403,
            "Forbidden",
            b"{\"error\":\"request-forbidden\"}\n".as_slice(),
        )
    } else {
        return None;
    };
    let content_type = if status == 421 {
        "text/plain; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    };
    Some(
        Http1RawResponse::new(status, reason, body.to_vec())
            .with_header("content-type", content_type)
            .with_header("content-security-policy", CONTENT_SECURITY_POLICY)
            .with_header("x-content-type-options", "nosniff")
            .with_header("x-frame-options", "DENY")
            .with_header("cross-origin-opener-policy", "same-origin")
            .with_header("cross-origin-resource-policy", "same-origin")
            .with_header("referrer-policy", "same-origin")
            .with_header(
                "permissions-policy",
                "camera=(), microphone=(), geolocation=(), payment=()",
            )
            .with_header("cache-control", "no-store, max-age=0"),
    )
}

fn ensure_auth_directory(directory: &Path) -> Result<(), ServerError> {
    if !directory.is_absolute()
        || directory
            .components()
            .any(|component| matches!(component, Component::CurDir | Component::ParentDir))
    {
        return Err(ServerError::InvalidAuthDirectory(
            "path must be absolute and normalized",
        ));
    }
    let parent = directory
        .parent()
        .ok_or(ServerError::InvalidAuthDirectory("path has no parent"))?;
    let parent_metadata = fs::symlink_metadata(parent)?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(ServerError::InvalidAuthDirectory(
            "parent must be a non-symlink directory",
        ));
    }
    if fs::canonicalize(parent)? != parent {
        return Err(ServerError::InvalidAuthDirectory(
            "parent cannot contain symlink components",
        ));
    }
    match fs::symlink_metadata(directory) {
        Ok(_metadata) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(directory)?;
            fs::File::open(parent)?.sync_all()?;
        }
        Err(error) => return Err(ServerError::Io(error)),
    }
    Ok(())
}

struct RouteFn<F> {
    state: AppState,
    func: F,
}

impl<F, Fut> Handler for RouteFn<F>
where
    F: Fn(Cx, AppState, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    fn call(&self, cx: &Cx, req: Request) -> Pin<Box<dyn Future<Output = Response> + Send + '_>> {
        let fut = (self.func)(cx.clone(), self.state.clone(), req);
        Box::pin(fut)
    }
}

fn route_fn<F, Fut>(state: &AppState, func: F) -> RouteFn<F>
where
    F: Fn(Cx, AppState, Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Response> + Send + 'static,
{
    RouteFn {
        state: state.clone(),
        func,
    }
}

#[derive(Clone)]
struct TermdeckMiddlewareLayer {
    state: AppState,
}

struct TermdeckMiddlewareHandler {
    state: AppState,
    inner: Box<dyn Handler>,
}

impl Layer<Box<dyn Handler>> for TermdeckMiddlewareLayer {
    type Service = TermdeckMiddlewareHandler;

    fn layer(&self, inner: Box<dyn Handler>) -> Self::Service {
        TermdeckMiddlewareHandler {
            state: self.state.clone(),
            inner,
        }
    }
}

impl Handler for TermdeckMiddlewareHandler {
    fn call(&self, cx: &Cx, req: Request) -> Pin<Box<dyn Future<Output = Response> + Send + '_>> {
        let cx = cx.clone();
        Box::pin(run_middleware_stack(
            cx,
            &self.state,
            self.inner.as_ref(),
            req,
        ))
    }
}

fn parse_json_body<T: for<'de> Deserialize<'de>>(request: &Request) -> Result<T, Response> {
    if request.body.len() > MAX_HTTP_REQUEST_BYTES {
        return Err(json_error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request-too-large",
        ));
    }
    serde_json::from_slice(&request.body)
        .map_err(|_| json_error_response(StatusCode::BAD_REQUEST, "invalid-request"))
}

fn path_param<'a>(request: &'a Request, name: &str) -> Result<&'a str, Response> {
    request
        .path_params
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| not_found_response(true))
}

fn request_base_path(request: &Request) -> RequestBasePath {
    request
        .extensions
        .get_typed_cloned::<RequestBasePath>()
        .unwrap_or_default()
}

fn request_session(request: &Request) -> Option<SessionContext> {
    request.extensions.get_typed_cloned::<SessionContext>()
}

fn build_router(state: AppState) -> Router {
    let s = &state;
    Router::new()
        .without_default_trace()
        .route("/", get(route_fn(s, |_, st, req| homepage(st, req))))
        .route(
            FRONTEND_CSS_PATH,
            get(route_fn(s, |_, _, req| frontend_css(req))),
        )
        .route(
            FRONTEND_JS_PATH,
            get(route_fn(s, |_, _, req| frontend_js(req))),
        )
        .route(
            CLIENT_FILES_PATH,
            get(route_fn(s, |_, _, req| client_files_js(req))),
        )
        .route(
            ACCOUNTS_PATH,
            get(route_fn(s, |_, _, req| accounts_js(req))),
        )
        .route(
            WORKSPACE_UI_PATH,
            get(route_fn(s, |_, _, req| workspace_ui_js(req))),
        )
        .route(
            WINDOW_HOME_PATH,
            get(route_fn(s, |_, _, req| window_home_js(req))),
        )
        .route(
            CODEX_PALETTE_PATH,
            get(route_fn(s, |_, _, req| codex_palette_js(req))),
        )
        .route(
            TERMINAL_COPY_PATH,
            get(route_fn(s, |_, _, req| terminal_copy_js(req))),
        )
        .route(
            TERMINAL_SCROLL_PATH,
            get(route_fn(s, |_, _, req| terminal_scroll_js(req))),
        )
        .route(
            TERMINAL_SESSION_PATH,
            get(route_fn(s, |_, _, req| terminal_session_js(req))),
        )
        .route(
            TERMINAL_CSS_PATH,
            get(route_fn(s, |_, _, req| terminal_css(req))),
        )
        .route(
            TERMINAL_JS_PATH,
            get(route_fn(s, |_, _, req| terminal_js(req))),
        )
        .route("/_termdeck/healthz", get(route_fn(s, |_, _, _| healthz())))
        .route("/_termdeck/readyz", get(route_fn(s, |_, st, _| readyz(st))))
        .route(
            SETUP_PATH,
            get(route_fn(s, |_, st, req| setup_page(st, req)))
                .post(route_fn(s, |_, st, req| setup_submit(st, req))),
        )
        .route(
            LOGIN_PATH,
            get(route_fn(s, |_, st, req| login_page(st, req)))
                .post(route_fn(s, |_, st, req| login_submit(st, req))),
        )
        .route(
            PAIRING_PATH,
            get(route_fn(s, |_, st, req| pairing_page(st, req)))
                .post(route_fn(s, |_, st, req| pairing_submit(st, req))),
        )
        .route(
            SESSION_PATH,
            get(route_fn(s, |_, st, req| session_info(st, req))),
        )
        .route(LOGOUT_PATH, post(route_fn(s, |_, st, req| logout(st, req))))
        .route(
            DEVICES_PATH,
            get(route_fn(s, |_, st, req| devices(st, req))),
        )
        .route(
            "/_termdeck/api/v1/machines",
            get(route_fn(s, |_, st, req| async move {
                machine_http::list(st, request_session(&req)).await
            }))
            .post(route_fn(s, |_, st, req| async move {
                let session = request_session(&req);
                machine_http::mutate(st, session, req).await
            })),
        )
        .route(
            "/_termdeck/api/v1/machines/current",
            get(route_fn(s, |_, st, req| async move {
                let headers = HeaderMap::from_web_request(&req);
                machine_http::current(st, request_session(&req), headers).await
            })),
        )
        .route(
            "/_termdeck/api/v1/client-files",
            post(route_fn(s, |_, st, req| async move {
                let session = request_session(&req);
                staging_http::operate(st, session, req).await
            })),
        )
        .route(
            "/_termdeck/api/v1/devices/:device_id/revoke",
            post(route_fn(s, |_, st, req| revoke_device(st, req))),
        )
        .route(
            "/_termdeck/api/v1/snapshot",
            get(route_fn(s, |_, st, req| api_snapshot(st, req))),
        )
        .route(
            "/_termdeck/api/v1/management",
            post(route_fn(s, |_, st, req| management(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug",
            get(route_fn(s, |_, st, req| api_window(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/hidden-tabs",
            get(route_fn(s, |_, st, req| tab_hidden(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/hidden-tabs/:session_id/restore",
            post(route_fn(s, |_, st, req| tab_restore(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/tabs",
            post(route_fn(s, |_, st, req| tab_create(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/tab",
            post(route_fn(s, |_, st, req| tab_mutate(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/recording",
            get(route_fn(s, |_, st, req| terminal_recording(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/capture",
            get(route_fn(s, |_, st, req| terminal_capture(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/control",
            get(route_fn(s, |_, st, req| terminal_control_status(st, req)))
                .post(route_fn(s, |_, st, req| terminal_control_acquire(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/control/heartbeat",
            post(route_fn(s, |_, st, req| {
                terminal_control_heartbeat(st, req)
            })),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/control/release",
            post(route_fn(s, |_, st, req| terminal_control_release(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/input/text",
            post(route_fn(s, |_, st, req| terminal_input_text(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/input/key",
            post(route_fn(s, |_, st, req| terminal_input_key(st, req))),
        )
        .route(
            "/_termdeck/api/v1/windows/:slug/panes/:pane_id/clipboard-image",
            post(route_fn(s, |_, st, req| terminal_clipboard_image(st, req))),
        )
        .route(
            "/_termdeck/ws/v1/windows/:slug/panes/:pane_id",
            get(route_fn(s, |_, st, req| terminal_websocket(st, req))),
        )
        .route(
            "/:slug/t/:pane_id",
            get(route_fn(s, |_, st, req| terminal_page(st, req))),
        )
        .route(
            "/:slug",
            get(route_fn(s, |_, st, req| window_page(st, req))),
        )
        .fallback(route_fn(s, |_, _, req| not_found(req)))
        .layer_including_not_found(TermdeckMiddlewareLayer { state })
}

async fn run_middleware_stack(
    cx: Cx,
    state: &AppState,
    inner: &dyn Handler,
    mut request: Request,
) -> Response {
    let headers = HeaderMap::from_web_request(&request);
    let forwarded_prefix_present = headers.contains_key(FORWARDED_PREFIX_HEADER);
    let base_path = match single_header(&headers, FORWARDED_PREFIX_HEADER) {
        None if forwarded_prefix_present => {
            return apply_security_headers(bad_request_response(
                "forwarded prefix must appear exactly once",
            ));
        }
        None => RequestBasePath::default(),
        Some(prefix) => {
            let proto = single_header(&headers, FORWARDED_PROTO_HEADER);
            let host = single_header(&headers, FORWARDED_HOST_HEADER);
            if prefix != EXTERNAL_BASE_PATH
                || proto != Some("https")
                || !matches!(host, Some("maxchat.semiotech.org") | Some("semiotech.org"))
            {
                return apply_security_headers(forbidden_response(
                    "forwarded prefix is not trusted",
                ));
            }
            RequestBasePath(EXTERNAL_BASE_PATH)
        }
    };
    request.extensions.insert_typed(base_path);

    let mut response = run_request_and_auth_gates(&cx, state, inner, &headers, request).await;
    response = apply_security_headers(response);

    if !base_path.as_str().is_empty() {
        if let Some(location) = response.header_value("location").map(ToOwned::to_owned)
            && location.starts_with('/')
            && !location.starts_with("//")
            && !location.starts_with(EXTERNAL_BASE_PATH)
        {
            response.set_header("location", base_path.prefixed(location.as_str()));
        }
        scope_response_cookie_paths(&mut response);
        response.set_header("x-termdeck-base-path", EXTERNAL_BASE_PATH);
    }
    response
}

fn scope_response_cookie_paths(response: &mut Response) {
    if response.set_cookies.is_empty() {
        return;
    }
    for cookie in &mut response.set_cookies {
        *cookie = cookie.replacen(ROOT_COOKIE_PATH, EXTERNAL_COOKIE_PATH, 1);
    }
}

async fn run_request_and_auth_gates(
    cx: &Cx,
    state: &AppState,
    inner: &dyn Handler,
    headers: &HeaderMap,
    mut request: Request,
) -> Response {
    if !host_is_allowed(headers) || !origin_matches_host_when_present(headers) {
        return text_response(
            MISDIRECTED_REQUEST,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"request authority is not allowed\n"),
        );
    }
    let path = request.path.clone();
    if !matches!(path.as_str(), "/_termdeck/healthz" | "/_termdeck/readyz")
        && !path.starts_with("/_termdeck/assets/")
    {
        state.activity.touch(unix_ms());
    }
    let Some(permit) = state.request_slots.try_acquire_owned() else {
        let mut response = text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"request capacity reached\n"),
        );
        response.set_header("retry-after", "1");
        return response;
    };
    let response = if let Some(auth) = state.auth.as_ref() {
        let method_is_safe = request.method.eq_ignore_ascii_case("GET")
            || request.method.eq_ignore_ascii_case("HEAD");
        if public_auth_route(path.as_str()) {
            if !method_is_safe && !unsafe_request_metadata_allowed(headers, auth.secure_cookies()) {
                forbidden_response("request metadata is not allowed")
            } else {
                inner.call(cx, request).await
            }
        } else {
            let context = if let Some(result) = auth.try_authenticate_fast(headers, unix_ms()) {
                match result {
                    Ok(context) => context,
                    Err(error) => {
                        drop(permit);
                        return authentication_error_response(error, path.as_str());
                    }
                }
            } else {
                let authenticate = Arc::clone(auth);
                let authenticate_headers = headers.clone();
                match spawn_blocking(move || {
                    authenticate.authenticate(&authenticate_headers, unix_ms())
                })
                .await
                {
                    Ok(context) => context,
                    Err(error) => {
                        drop(permit);
                        return authentication_error_response(error, path.as_str());
                    }
                }
            };
            if !method_is_safe {
                if !unsafe_request_metadata_allowed(headers, auth.secure_cookies()) {
                    drop(permit);
                    return forbidden_response("request metadata is not allowed");
                }
                if let Some(result) = auth.try_verify_csrf_fast(headers, &context, unix_ms()) {
                    if let Err(error) = result {
                        drop(permit);
                        return authentication_error_response(error, path.as_str());
                    }
                } else {
                    let verify = Arc::clone(auth);
                    let verify_headers = headers.clone();
                    let verify_context = context.clone();
                    if let Err(error) = spawn_blocking(move || {
                        verify.verify_csrf(&verify_headers, &verify_context, unix_ms())
                    })
                    .await
                    {
                        drop(permit);
                        return authentication_error_response(error, path.as_str());
                    }
                }
            }
            request.extensions.insert_typed(context);
            inner.call(cx, request).await
        }
    } else {
        inner.call(cx, request).await
    };
    drop(permit);
    response
}

fn public_auth_route(path: &str) -> bool {
    matches!(
        path,
        FRONTEND_CSS_PATH
            | FRONTEND_JS_PATH
            | CLIENT_FILES_PATH
            | ACCOUNTS_PATH
            | WORKSPACE_UI_PATH
            | WINDOW_HOME_PATH
            | CODEX_PALETTE_PATH
            | TERMINAL_COPY_PATH
            | TERMINAL_SCROLL_PATH
            | TERMINAL_SESSION_PATH
            | TERMINAL_CSS_PATH
            | TERMINAL_JS_PATH
            | "/_termdeck/healthz"
            | "/_termdeck/readyz"
            | SETUP_PATH
            | LOGIN_PATH
            | PAIRING_PATH
    )
}

fn apply_security_headers(mut response: Response) -> Response {
    response.set_header("content-security-policy", CONTENT_SECURITY_POLICY);
    response.set_header("x-content-type-options", "nosniff");
    response.set_header("x-frame-options", "DENY");
    response.set_header("cross-origin-opener-policy", "same-origin");
    response.set_header("cross-origin-resource-policy", "same-origin");
    // Chromium also strips the Origin on native POST forms under
    // no-referrer. Keep same-origin form provenance without disclosing
    // paths to other origins; the request/CSRF gates remain strict.
    response.set_header("referrer-policy", "same-origin");
    response.set_header(
        "permissions-policy",
        "camera=(), microphone=(), geolocation=(), payment=()",
    );
    // Release URLs can be reused by clients and intermediate caches. A stale
    // script must never hide current controls or call an outdated API. Static
    // assets that explicitly verified their content hash may opt into immutable
    // caching via `static_asset_response`.
    if !response.has_header("cache-control") {
        response.set_header("cache-control", "no-store, max-age=0");
    }
    response
}

struct AssetMeta {
    hash12: String,
    etag_str: String,
    href: String,
    gzip: Option<Bytes>,
    brotli: Option<Bytes>,
}

fn compute_asset_meta(path: &'static str, bytes: &'static [u8]) -> AssetMeta {
    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    let hash12 = hex[..12].to_owned();
    let etag_str = format!("\"{hex}\"");
    let href = format!("{path}?h={hash12}");
    let gzip = compress_bytes(ContentEncoding::Gzip, bytes);
    let brotli = compress_bytes(ContentEncoding::Brotli, bytes);
    AssetMeta {
        hash12,
        etag_str,
        href,
        gzip,
        brotli,
    }
}

fn app_css_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(FRONTEND_CSS_PATH, APP_CSS))
}

fn app_js_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(FRONTEND_JS_PATH, APP_JS))
}

fn client_files_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(CLIENT_FILES_PATH, CLIENT_FILES_JS))
}

fn accounts_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(ACCOUNTS_PATH, ACCOUNTS_JS))
}

fn workspace_ui_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(WORKSPACE_UI_PATH, WORKSPACE_UI_JS))
}

fn window_home_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(WINDOW_HOME_PATH, WINDOW_HOME_JS))
}

fn codex_palette_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(CODEX_PALETTE_PATH, CODEX_PALETTE_JS))
}

fn terminal_copy_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(TERMINAL_COPY_PATH, TERMINAL_COPY_JS))
}

fn terminal_scroll_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(TERMINAL_SCROLL_PATH, TERMINAL_SCROLL_JS))
}

fn terminal_session_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(TERMINAL_SESSION_PATH, TERMINAL_SESSION_JS))
}

fn terminal_css_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(TERMINAL_CSS_PATH, TERMINAL_CSS))
}

fn terminal_js_asset() -> &'static AssetMeta {
    static META: OnceLock<AssetMeta> = OnceLock::new();
    META.get_or_init(|| compute_asset_meta(TERMINAL_JS_PATH, TERMINAL_JS))
}

fn header_matches_etag(headers: &HeaderMap, etag_str: &str) -> bool {
    headers.get("if-none-match").is_some_and(|value| {
        value
            .split(',')
            .map(str::trim)
            .any(|tag| tag == "*" || tag.trim_start_matches("W/") == etag_str)
    })
}

fn static_asset_response(
    request: &Request,
    content_type: &'static str,
    meta: &'static AssetMeta,
    body: &'static [u8],
) -> Response {
    let headers = HeaderMap::from_web_request(request);
    let matched_hash = request
        .query
        .as_deref()
        .and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("h=")))
        .is_some_and(|value| value == meta.hash12);
    if matched_hash && header_matches_etag(&headers, meta.etag_str.as_str()) {
        let mut response = Response::empty(StatusCode::NOT_MODIFIED);
        response.set_header("etag", meta.etag_str.as_str());
        response.set_header("vary", "Accept-Encoding");
        response.set_header("cache-control", "public, max-age=31536000, immutable");
        return response;
    }
    let chosen = headers.get("accept-encoding").and_then(|accept| {
        match negotiate_encoding(
            Some(accept),
            &[ContentEncoding::Brotli, ContentEncoding::Gzip],
        ) {
            Some(ContentEncoding::Brotli) => meta.brotli.as_ref().map(|b| ("br", b.clone())),
            Some(ContentEncoding::Gzip) => meta.gzip.as_ref().map(|b| ("gzip", b.clone())),
            _ => None,
        }
    });
    let mut response = match chosen {
        Some((encoding, compressed)) => {
            let mut resp = text_response(StatusCode::OK, content_type, compressed);
            resp.set_header("content-encoding", encoding);
            resp
        }
        None => text_response(StatusCode::OK, content_type, Bytes::from_static(body)),
    };
    response.set_header("etag", meta.etag_str.as_str());
    response.set_header("vary", "Accept-Encoding");
    if matched_hash {
        response.set_header("cache-control", "public, max-age=31536000, immutable");
    }
    response
}

async fn homepage(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    publication_response(&state.cache, |publication| {
        (
            "text/html; charset=utf-8",
            html_bytes_for_base(&publication.homepage_html, base_path),
        )
    })
}

async fn frontend_css(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/css; charset=utf-8",
        app_css_asset(),
        APP_CSS,
    )
}

async fn frontend_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        app_js_asset(),
        APP_JS,
    )
}

async fn client_files_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        client_files_asset(),
        CLIENT_FILES_JS,
    )
}

async fn accounts_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        accounts_asset(),
        ACCOUNTS_JS,
    )
}

async fn workspace_ui_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        workspace_ui_asset(),
        WORKSPACE_UI_JS,
    )
}

async fn window_home_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        window_home_asset(),
        WINDOW_HOME_JS,
    )
}

async fn codex_palette_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        codex_palette_asset(),
        CODEX_PALETTE_JS,
    )
}

async fn terminal_copy_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        terminal_copy_asset(),
        TERMINAL_COPY_JS,
    )
}

async fn terminal_scroll_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        terminal_scroll_asset(),
        TERMINAL_SCROLL_JS,
    )
}

async fn terminal_session_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        terminal_session_asset(),
        TERMINAL_SESSION_JS,
    )
}

async fn terminal_css(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/css; charset=utf-8",
        terminal_css_asset(),
        TERMINAL_CSS,
    )
}

async fn terminal_js(request: Request) -> Response {
    static_asset_response(
        &request,
        "text/javascript; charset=utf-8",
        terminal_js_asset(),
        TERMINAL_JS,
    )
}

async fn setup_page(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(false);
    };
    match auth.password_configured() {
        Ok(true) => redirect_response(LOGIN_PATH),
        Ok(false) => password_page_response(StatusCode::OK, PasswordPage::Setup, None, base_path),
        Err(_error) => internal_error_response(),
    }
}

async fn login_page(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(false);
    };
    match auth.password_configured() {
        Ok(true) => password_page_response(StatusCode::OK, PasswordPage::Login, None, base_path),
        Ok(false) => redirect_response(SETUP_PATH),
        Err(_error) => internal_error_response(),
    }
}

async fn setup_submit(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let headers = HeaderMap::from_web_request(&request);
    password_submit(state, headers, request.body, PasswordPage::Setup, base_path).await
}

async fn login_submit(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let headers = HeaderMap::from_web_request(&request);
    password_submit(state, headers, request.body, PasswordPage::Login, base_path).await
}

async fn password_submit(
    state: AppState,
    headers: HeaderMap,
    body: Bytes,
    page: PasswordPage,
    base_path: RequestBasePath,
) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(false);
    };
    let configured = match auth.password_configured() {
        Ok(value) => value,
        Err(_error) => return internal_error_response(),
    };
    if page == PasswordPage::Setup && configured {
        return redirect_response(LOGIN_PATH);
    }
    if page == PasswordPage::Login && !configured {
        return redirect_response(SETUP_PATH);
    }
    if !form_content_type(&headers) {
        return password_page_response(
            StatusCode::BAD_REQUEST,
            page,
            Some("The submitted form was invalid."),
            base_path,
        );
    }
    let form = match parse_password_form(&body, page) {
        Ok(value) => value,
        Err(()) => {
            return password_page_response(
                StatusCode::BAD_REQUEST,
                page,
                Some("Enter a valid password."),
                base_path,
            );
        }
    };
    if page == PasswordPage::Setup
        && form
            .confirmation
            .as_ref()
            .is_none_or(|confirmation| confirmation.as_str() != form.password.as_str())
    {
        return password_page_response(
            StatusCode::BAD_REQUEST,
            page,
            Some("The two passwords do not match."),
            base_path,
        );
    }
    let Some(permit) = state.password_slots.try_acquire_owned() else {
        return password_capacity_response();
    };
    let operation_auth = Arc::clone(auth);
    let cookie_auth = Arc::clone(auth);
    let password = form.password;
    let device_label = form.device_label;
    let now_ms = unix_ms();
    let operation = spawn_blocking(move || {
        let _permit = permit;
        match page {
            PasswordPage::Setup => {
                operation_auth.setup_password(password.as_str(), device_label.as_str(), now_ms)
            }
            PasswordPage::Login => {
                operation_auth.login_password(password.as_str(), device_label.as_str(), now_ms)
            }
        }
    })
    .await;
    let session = match operation {
        Ok(value) => value,
        Err(error) => return password_error_response(error, page, base_path),
    };
    authenticated_session_redirect(cookie_auth.as_ref(), &session, "/")
}

fn authenticated_session_redirect(
    auth: &HttpAuth,
    session: &AuthenticatedSession,
    location: &'static str,
) -> Response {
    let cookies = match auth.session_cookie_headers(session, unix_ms()) {
        Ok(value) => value,
        Err(_error) => return internal_error_response(),
    };
    let mut response = redirect_response(location);
    for cookie in cookies {
        response.append_set_cookie(cookie);
    }
    response
}

async fn pairing_page(state: AppState, _request: Request) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(false);
    };
    match auth.password_configured() {
        Ok(true) => redirect_response(LOGIN_PATH),
        Ok(false) => redirect_response(SETUP_PATH),
        Err(_error) => internal_error_response(),
    }
}

async fn pairing_submit(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let headers = HeaderMap::from_web_request(&request);
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(false);
    };
    if !form_content_type(&headers) {
        return bad_request_response("invalid pairing request");
    }
    let invitation_secret = match parse_pairing_form(&request.body) {
        Ok(value) => value,
        Err(()) => return bad_request_response("invalid pairing request"),
    };
    let session = match auth.pair(invitation_secret.as_str(), unix_ms()) {
        Ok(value) => value,
        Err(error) => return pairing_error_response(error, base_path),
    };
    let cookies = match auth.session_cookie_headers(&session, unix_ms()) {
        Ok(value) => value,
        Err(error) => return authentication_error_response(error, PAIRING_PATH),
    };
    let mut response = redirect_response("/");
    for cookie in cookies {
        response.append_set_cookie(cookie);
    }
    response
}

async fn session_info(state: AppState, request: Request) -> Response {
    if state.auth.is_none() {
        return not_found_response(true);
    }
    let Some(context) = request_session(&request) else {
        return internal_error_response();
    };
    json_response(
        StatusCode::OK,
        &SessionDto {
            schema: "termdeck.auth-session.v1",
            session_id: context.session_id().as_str(),
            device_id: context.device_id().as_str(),
            device_label: context.device_label(),
            created_at_unix_ms: context.created_at_ms(),
            expires_at_unix_ms: context.expires_at_ms(),
        },
    )
}

async fn logout(state: AppState, request: Request) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(true);
    };
    let Some(context) = request_session(&request) else {
        return internal_error_response();
    };
    if let Err(error) = auth.revoke_session(context.session_id(), unix_ms()) {
        return authentication_error_response(error, LOGOUT_PATH);
    }
    let cookies = match auth.clearing_cookie_headers() {
        Ok(value) => value,
        Err(error) => return authentication_error_response(error, LOGOUT_PATH),
    };
    let mut response = json_response(
        StatusCode::OK,
        &MutationResultDto {
            ok: true,
            result: "session-revoked",
        },
    );
    for cookie in cookies {
        response.append_set_cookie(cookie);
    }
    response
}

async fn devices(state: AppState, request: Request) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(true);
    };
    let Some(context) = request_session(&request) else {
        return internal_error_response();
    };
    let records = match auth.devices() {
        Ok(value) => value,
        Err(error) => return authentication_error_response(error, DEVICES_PATH),
    };
    let devices = records
        .iter()
        .map(|record| DeviceDto {
            device_id: record.device_id().as_str(),
            label: record.label(),
            created_at_unix_ms: record.created_at_ms(),
            revoked_at_unix_ms: record.revoked_at_ms(),
            current: record.device_id() == context.device_id(),
        })
        .collect::<Vec<_>>();
    json_response(
        StatusCode::OK,
        &DevicesEnvelopeDto {
            schema: "termdeck.auth-devices.v1",
            devices,
        },
    )
}

async fn revoke_device(state: AppState, request: Request) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return not_found_response(true);
    };
    let Some(context) = request_session(&request) else {
        return internal_error_response();
    };
    let device_id = match path_param(&request, "device_id") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let device_id = match AuthenticatedDeviceId::parse(device_id) {
        Ok(value) => value,
        Err(_error) => return not_found_response(true),
    };
    let changed = match auth.revoke_device(&device_id, unix_ms()) {
        Ok(value) => value,
        Err(error) => return authentication_error_response(error, DEVICES_PATH),
    };
    if !changed {
        return not_found_response(true);
    }
    let self_revoked = &device_id == context.device_id();
    let mut response = json_response(
        StatusCode::OK,
        &MutationResultDto {
            ok: true,
            result: if self_revoked {
                "current-device-revoked"
            } else {
                "device-revoked"
            },
        },
    );
    if self_revoked {
        let cookies = match auth.clearing_cookie_headers() {
            Ok(value) => value,
            Err(error) => return authentication_error_response(error, DEVICES_PATH),
        };
        for cookie in cookies {
            response.append_set_cookie(cookie);
        }
    }
    response
}

async fn window_page(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    publication_response(&state.cache, |publication| {
        publication.windows.get(&slug).map_or_else(
            || {
                (
                    "text/html; charset=utf-8",
                    Bytes::from(render_not_found_page(&slug, base_path)),
                )
            },
            |window| {
                (
                    "text/html; charset=utf-8",
                    html_bytes_for_base(&window.html, base_path),
                )
            },
        )
    })
    .with_status_if_missing(&state.cache, &slug, false)
}

async fn api_snapshot(state: AppState, request: Request) -> Response {
    let headers = HeaderMap::from_web_request(&request);
    snapshot_json_response(
        &headers,
        &state.cache,
        |publication| {
            Some((
                publication.full_json.clone(),
                publication.full_json_gzip.clone(),
                publication.full_etag_str.as_str(),
            ))
        },
        b"",
    )
}

async fn api_window(state: AppState, request: Request) -> Response {
    let headers = HeaderMap::from_web_request(&request);
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    snapshot_json_response(
        &headers,
        &state.cache,
        |publication| {
            publication.windows.get(&slug).map(|window| {
                (
                    window.json.clone(),
                    window.json_gzip.clone(),
                    window.etag_str.as_str(),
                )
            })
        },
        b"{\"error\":\"window-not-found\"}\n",
    )
    .with_status_if_missing(&state.cache, &slug, true)
}

#[derive(Deserialize)]
struct TerminalControlRequest {
    #[serde(default)]
    takeover: bool,
}

#[derive(Deserialize)]
struct TerminalTextRequest {
    sequence: u64,
    text: String,
}

#[derive(Deserialize)]
struct TerminalKeyRequest {
    sequence: u64,
    key: String,
}

#[derive(Clone)]
struct ResolvedWindow {
    id: String,
    name: String,
}

#[derive(Clone)]
struct ResolvedPane {
    window_name: String,
    session_id: Option<String>,
    pane_title: String,
    cwd: String,
    tmux_target: String,
    tmux_pane_id: Option<String>,
}

fn terminal_context(
    state: &AppState,
    context: Option<SessionContext>,
) -> Result<(Arc<TerminalService>, SessionContext), Box<Response>> {
    let Some(terminal) = state.terminal.as_ref() else {
        return Err(Box::new(not_found_response(true)));
    };
    let Some(context) = context else {
        return Err(Box::new(internal_error_response()));
    };
    Ok((Arc::clone(terminal), context))
}

fn controller_actor(context: &SessionContext) -> String {
    format!(
        "{}:{}",
        context.device_id().as_str(),
        context.session_id().as_str()
    )
}

fn stream_controller_actor(context: &SessionContext) -> Result<String, Box<Response>> {
    let mut nonce = [0_u8; 16];
    if getrandom::fill(&mut nonce).is_err() {
        return Err(Box::new(internal_error_response()));
    }
    let mut actor = controller_actor(context);
    actor.push_str(":ws-");
    for byte in nonce {
        use std::fmt::Write as _;
        if write!(&mut actor, "{byte:02x}").is_err() {
            return Err(Box::new(internal_error_response()));
        }
    }
    Ok(actor)
}

fn resolve_pane(
    cache: &SnapshotCache,
    slug: &str,
    pane_id: &str,
) -> Result<ResolvedPane, Box<Response>> {
    let pane = resolve_saved_pane(cache, slug, pane_id)?;
    if pane.tmux_target.is_empty() {
        return Err(Box::new(json_error_response(
            StatusCode::CONFLICT,
            "pane-has-no-tmux-target",
        )));
    }
    Ok(pane)
}

fn resolve_saved_pane(
    cache: &SnapshotCache,
    slug: &str,
    pane_id: &str,
) -> Result<ResolvedPane, Box<Response>> {
    let publication = match cache.availability(unix_ms()) {
        CacheAvailability::Ready(value)
        | CacheAvailability::Degraded {
            snapshot: value, ..
        } => value,
        CacheAvailability::Expired => {
            return Err(Box::new(json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "snapshot-stale-expired",
            )));
        }
        CacheAvailability::Unavailable => {
            return Err(Box::new(json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "snapshot-unavailable",
            )));
        }
    };
    let Some(window) = publication
        .snapshot
        .windows()
        .iter()
        .find(|window| window.route().slug() == slug)
    else {
        return Err(Box::new(json_error_response(
            StatusCode::NOT_FOUND,
            "window-not-found",
        )));
    };
    let Some(pane) = window
        .panes()
        .iter()
        .find(|pane| pane.id().as_str() == pane_id)
    else {
        return Err(Box::new(json_error_response(
            StatusCode::NOT_FOUND,
            "pane-not-found",
        )));
    };
    let tmux_target = pane.tmux_target().unwrap_or("");
    Ok(ResolvedPane {
        window_name: window.name().to_owned(),
        session_id: pane.session_id().map(|value| value.as_str().to_owned()),
        pane_title: pane.title().to_owned(),
        cwd: pane.cwd().to_owned(),
        tmux_target: tmux_target.to_owned(),
        tmux_pane_id: pane.tmux_pane_id().map(ToOwned::to_owned),
    })
}

fn resolve_window(cache: &SnapshotCache, slug: &str) -> Result<ResolvedWindow, Box<Response>> {
    let publication = match cache.availability(unix_ms()) {
        CacheAvailability::Ready(value)
        | CacheAvailability::Degraded {
            snapshot: value, ..
        } => value,
        CacheAvailability::Expired => {
            return Err(Box::new(json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "snapshot-stale-expired",
            )));
        }
        CacheAvailability::Unavailable => {
            return Err(Box::new(json_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "snapshot-unavailable",
            )));
        }
    };
    let Some(window) = publication
        .snapshot
        .windows()
        .iter()
        .find(|window| window.route().slug() == slug)
    else {
        return Err(Box::new(json_error_response(
            StatusCode::NOT_FOUND,
            "window-not-found",
        )));
    };
    Ok(ResolvedWindow {
        id: window.id().as_str().to_owned(),
        name: window.name().to_owned(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTabRequest {
    cwd: Option<String>,
    name: Option<String>,
    command: Option<String>,
    #[serde(default)]
    pinned: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TabMutationRequest {
    action: String,
    name: Option<String>,
    confirmation: Option<String>,
}

fn tab_action_context(
    state: &AppState,
    context: Option<&SessionContext>,
) -> Result<Arc<TabActionService>, Box<Response>> {
    if context.is_none() {
        return Err(Box::new(internal_error_response()));
    }
    let Some(actions) = state.tab_actions.as_ref() else {
        return Err(Box::new(not_found_response(true)));
    };
    Ok(Arc::clone(actions))
}

async fn management(state: AppState, http_request: Request) -> Response {
    let context = request_session(&http_request);
    let mut request: serde_json::Value = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if request.get("_actor_session").is_some() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"ok":false,"error":"invalid request field"}),
        );
    }
    if request.get("operation").and_then(serde_json::Value::as_str) == Some("launch-options")
        || request.get("operation").and_then(serde_json::Value::as_str) == Some("create-window")
            && (request.get("workspace_id").is_some() || request.get("workspace_path").is_some())
    {
        return staging_http::operate(state, context, http_request).await;
    }
    if matches!(
        request.get("operation").and_then(serde_json::Value::as_str),
        Some("create-window" | "kill-window" | "switch-account" | "switch-all-accounts")
    ) {
        let valid_id = request
            .get("request_id")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| {
                s.len() == 32
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            });
        if !valid_id {
            return json_response(
                StatusCode::BAD_REQUEST,
                &serde_json::json!({"ok":false,"error":"creation request ID required"}),
            );
        }
        let Some(ref session) = context else {
            return forbidden_response("authentication is required");
        };
        request["_actor_session"] = session.session_id().as_str().into();
    }
    let actions = match tab_action_context(&state, context.as_ref()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    match actions.manage(request).await {
        Ok(value) => {
            if let Some(engine) = state.refresh.as_ref() {
                let _refresh = engine.refresh().await;
            }
            json_response(StatusCode::OK, &value)
        }
        Err(error) => tab_action_error_response(error),
    }
}

async fn tab_create(state: AppState, http_request: Request) -> Response {
    let context = request_session(&http_request);
    let actions = match tab_action_context(&state, context.as_ref()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&http_request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let request: NewTabRequest = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let window = match resolve_window(&state.cache, slug.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let cwd = match request.cwd {
        Some(cwd) => cwd,
        None => match std::env::var("HOME") {
            Ok(home) => home,
            Err(_) => return internal_error_response(),
        },
    };
    match actions
        .create(
            window.id.as_str(),
            window.name.as_str(),
            cwd.as_str(),
            request.name.as_deref(),
            request.command.as_deref(),
            request.pinned,
        )
        .await
    {
        Ok(value) => {
            if let Some(engine) = state.refresh.as_ref() {
                let _refresh = engine.refresh().await;
            }
            json_response(StatusCode::CREATED, &value)
        }
        Err(error) => tab_action_error_response(error),
    }
}

async fn tab_hidden(state: AppState, request: Request) -> Response {
    let context = request_session(&request);
    let actions = match tab_action_context(&state, context.as_ref()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value,
        Err(response) => return response,
    };
    let window = match resolve_window(&state.cache, slug) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    match actions.hidden(&window.id).await {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => tab_action_error_response(error),
    }
}

async fn tab_restore(state: AppState, request: Request) -> Response {
    let context = request_session(&request);
    let actions = match tab_action_context(&state, context.as_ref()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let session_id = match path_param(&request, "session_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let window = match resolve_window(&state.cache, &slug) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    match actions.restore(&window.id, &window.name, &session_id).await {
        Ok(value) => {
            if let Some(engine) = state.refresh.as_ref() {
                let _refresh = engine.refresh().await;
            }
            json_response(StatusCode::OK, &value)
        }
        Err(error) => tab_action_error_response(error),
    }
}

async fn tab_mutate(state: AppState, http_request: Request) -> Response {
    let context = request_session(&http_request);
    let actions = match tab_action_context(&state, context.as_ref()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&http_request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&http_request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let request: TabMutationRequest = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(session_id) = pane.session_id.as_deref() else {
        return json_error_response(StatusCode::CONFLICT, "pane-has-no-session-identity");
    };
    if request.action == "rename" {
        let Some(name) = request.name.as_deref() else {
            return json_error_response(StatusCode::BAD_REQUEST, "tab-name-required");
        };
        return match actions.rename(session_id, name).await {
            Ok(value) => {
                if let Some(engine) = state.refresh.as_ref() {
                    let _refresh = engine.refresh().await;
                }
                json_response(StatusCode::OK, &value)
            }
            Err(error) => tab_action_error_response(error),
        };
    }
    let action = match ExistingTabAction::parse(request.action.as_str()) {
        Ok(value) => value,
        Err(error) => return tab_action_error_response(error),
    };
    match actions
        .existing(session_id, action, request.confirmation.as_deref())
        .await
    {
        Ok(value) => {
            if let Some(engine) = state.refresh.as_ref() {
                let _refresh = engine.refresh().await;
            }
            json_response(StatusCode::OK, &value)
        }
        Err(error) => tab_action_error_response(error),
    }
}

fn tab_action_error_response(error: TabActionError) -> Response {
    let (status, code) = match error {
        TabActionError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "tab-action-busy"),
        TabActionError::InvalidAction => (StatusCode::BAD_REQUEST, "tab-action-invalid"),
        TabActionError::InvalidCommand => (StatusCode::BAD_REQUEST, "tab-command-invalid"),
        TabActionError::InvalidConfirmation => (StatusCode::CONFLICT, "tab-confirmation-invalid"),
        TabActionError::InvalidCwd => (StatusCode::BAD_REQUEST, "tab-cwd-invalid"),
        TabActionError::InvalidIdentity => (StatusCode::BAD_REQUEST, "tab-identity-invalid"),
        TabActionError::InvalidName => (StatusCode::BAD_REQUEST, "tab-name-invalid"),
        TabActionError::InvalidPath(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "tab-service-invalid")
        }
        TabActionError::OutputTooLarge { .. } => {
            (StatusCode::BAD_GATEWAY, "tab-action-output-too-large")
        }
        TabActionError::ProcessFailed { .. } => (StatusCode::CONFLICT, "tab-action-failed"),
        TabActionError::Timeout => (StatusCode::GATEWAY_TIMEOUT, "tab-action-timeout"),
        TabActionError::Io(_) | TabActionError::Json(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, "tab-action-internal")
        }
    };
    let mut response = json_error_response(status, code);
    if status == StatusCode::SERVICE_UNAVAILABLE {
        response.set_header("retry-after", "1");
    }
    response
}

async fn terminal_page(state: AppState, request: Request) -> Response {
    let base_path = request_base_path(&request);
    if terminal_context(&state, request_session(&request)).is_err() {
        return not_found_response(false);
    }
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut output = String::with_capacity(4_096);
    output.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,interactive-widget=resizes-content,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#070a10\"><title>");
    escape_html_into(&mut output, pane.pane_title.as_str());
    output.push_str(" · t1000</title><link rel=\"stylesheet\" href=\"");
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"><link rel=\"stylesheet\" href=\"");
    output.push_str(terminal_css_asset().href.as_str());
    output.push_str("\"><script defer src=\"");
    output.push_str(terminal_js_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(client_files_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(accounts_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(codex_palette_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(workspace_ui_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_copy_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_scroll_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_session_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(app_js_asset().href.as_str());
    output.push_str("\"></script></head><body class=\"terminal-page\"><main id=\"termdeck-app\" class=\"terminal-page-main\" data-termdeck-page=\"terminal\" data-termdeck-slug=\"");
    escape_html_into(&mut output, slug.as_str());
    output.push_str("\" data-termdeck-pane=\"");
    escape_html_into(&mut output, pane_id.as_str());
    output.push_str("\"><header class=\"terminal-page-header\"><nav><a href=\"/");
    escape_html_into(&mut output, slug.as_str());
    output.push_str("\">← ");
    escape_html_into(&mut output, pane.window_name.as_str());
    output.push_str("</a></nav><div class=\"terminal-page-identity\"><strong>");
    escape_html_into(&mut output, pane.pane_title.as_str());
    output.push_str("</strong><span class=\"path\">");
    escape_html_into(&mut output, pane.cwd.as_str());
    output.push_str("</span></div><span id=\"terminal-status\" class=\"terminal-status\" role=\"status\" aria-live=\"polite\">Connecting…</span></header><section id=\"terminal-shell\" class=\"xterm-shell\" aria-label=\"Interactive terminal\"><div id=\"terminal-xterm\" class=\"xterm-host\" data-termdeck-terminal=\"1\"></div><div id=\"terminal-overlay\" class=\"terminal-overlay\" hidden></div></section></main></body></html>");
    let output = html_for_base(prefix_html_template(output), base_path);
    if ensure_response_bound(output.len()).is_err() {
        return internal_error_response();
    }
    text_response(
        StatusCode::OK,
        "text/html; charset=utf-8",
        Bytes::from(output),
    )
}

fn websocket_protocol_allowed(headers: &HeaderMap) -> bool {
    headers.get("sec-websocket-protocol").is_some_and(|value| {
        value
            .split(',')
            .any(|protocol| protocol.trim() == "termdeck.terminal.v1")
    })
}

/// Checks if the client offered an RFC 7692 `permessage-deflate` profile
/// compatible with `asupersync`'s bounded 15-bit no-context-takeover codec.
/// Incompatible offers gracefully degrade to uncompressed WebSocket.
fn supports_permessage_deflate(headers: &HeaderMap) -> bool {
    let Some(header) = headers.get("sec-websocket-extensions") else {
        return false;
    };
    header.split(',').any(|offer| {
        let mut fields = offer.split(';').map(str::trim);
        if fields.next() != Some("permessage-deflate") {
            return false;
        }
        let mut seen_server_no_ctx = false;
        let mut seen_client_no_ctx = false;
        let mut seen_server_win = false;
        let mut seen_client_win = false;
        for field in fields {
            if field.is_empty() {
                continue;
            }
            let (name, value) = field
                .split_once('=')
                .map_or((field, None), |(k, v)| (k.trim(), Some(v.trim())));
            let is_fifteen = |v: &str| v.trim_matches('"') == "15";
            match name {
                "server_no_context_takeover" if value.is_none() && !seen_server_no_ctx => {
                    seen_server_no_ctx = true;
                }
                "client_no_context_takeover" if value.is_none() && !seen_client_no_ctx => {
                    seen_client_no_ctx = true;
                }
                "server_max_window_bits" if value.is_some_and(is_fifteen) && !seen_server_win => {
                    seen_server_win = true;
                }
                "client_max_window_bits"
                    if !seen_client_win && (value.is_none() || value.is_some_and(is_fifteen)) =>
                {
                    seen_client_win = true;
                }
                _ => return false,
            }
        }
        true
    })
}

fn is_local_or_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Enable RFC 7692 `permessage-deflate` only for WAN/proxied links (such as
/// Cloudflare `/t1000` or public `X-Forwarded-For`), skipping pure-Rust deflate
/// overhead on direct loopback and gigabit LAN sockets (adapted from t3code).
fn should_enable_websocket_deflate(headers: &HeaderMap) -> bool {
    if !supports_permessage_deflate(headers) {
        return false;
    }
    if headers.get(FORWARDED_PREFIX_HEADER) == Some(EXTERNAL_BASE_PATH) {
        return true;
    }
    if let Some(forwarded) = headers.get("x-forwarded-for") {
        let first = forwarded.split(',').next().map_or("", str::trim);
        if let Ok(ip) = IpAddr::from_str(first) {
            return !is_local_or_private_ip(ip);
        }
    }
    false
}

async fn terminal_websocket(state: AppState, request: Request) -> Response {
    let headers = HeaderMap::from_web_request(&request);
    if !websocket_protocol_allowed(&headers) {
        return json_error_response(StatusCode::BAD_REQUEST, "terminal-protocol-required");
    }
    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let actor = match stream_controller_actor(&context) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(auth) = state.auth else {
        return internal_error_response();
    };
    let Some(runtime) = state.runtime else {
        return internal_error_response();
    };
    let enable_deflate = should_enable_websocket_deflate(&headers);
    let mut websocket = match WebSocketUpgrade::from_request(request) {
        Ok(value) => value,
        Err(_) => return json_error_response(StatusCode::BAD_REQUEST, "invalid-websocket-upgrade"),
    };
    if enable_deflate {
        websocket = websocket.extensions(["permessage-deflate"]);
    }
    let activity = state.activity.clone();
    websocket
        .protocols(["termdeck.terminal.v1"])
        .skip_origin_check()
        .on_upgrade(move |cx, socket| async move {
            let _stream_guard = activity.enter_stream();
            run_terminal_socket(
                cx,
                socket,
                runtime,
                terminal,
                StreamPane {
                    journal_id: pane.session_id.unwrap_or_else(|| pane_id.clone()),
                    pane_id,
                    tmux_target: pane.tmux_target,
                    tmux_pane_id: pane.tmux_pane_id,
                },
                actor,
                auth,
                context,
            )
            .await;
        })
}

async fn terminal_recording(state: AppState, request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane = match resolve_saved_pane(&state.cache, &slug, &pane_id) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let journal_id = pane.session_id.unwrap_or(pane_id);
    let mut generation = None;
    let mut offset = None;
    for part in request
        .query
        .as_deref()
        .unwrap_or("")
        .split('&')
        .filter(|part| !part.is_empty())
    {
        match part.split_once('=') {
            Some(("generation", value)) if generation.is_none() && value.len() <= 128 => {
                generation = Some(value.to_owned())
            }
            Some(("offset", value)) if offset.is_none() => match value.parse::<u64>() {
                Ok(value) => offset = Some(value),
                Err(_) => {
                    return json_error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid-recording-position",
                    );
                }
            },
            _ => {
                return json_error_response(StatusCode::BAD_REQUEST, "invalid-recording-position");
            }
        }
    }
    let Some(root) = terminal.output_journal_root.clone() else {
        return json_error_response(StatusCode::SERVICE_UNAVAILABLE, "recording-unavailable");
    };
    let result = spawn_blocking(move || {
        output_journal::read_page(&root, &journal_id, generation, offset.unwrap_or(8))
    })
    .await;
    let Some(auth) = state.auth.as_ref() else {
        return json_error_response(StatusCode::UNAUTHORIZED, "authentication-required");
    };
    let auth = Arc::clone(auth);
    if spawn_blocking(move || auth.require_session(&context, unix_ms()))
        .await
        .is_err()
    {
        return json_error_response(StatusCode::UNAUTHORIZED, "authentication-required");
    }
    match result {
        Ok(page) => json_response(StatusCode::OK, &page),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            json_error_response(StatusCode::NOT_FOUND, "recording-not-found")
        }
        _ => json_error_response(StatusCode::CONFLICT, "recording-unreadable"),
    }
}

async fn terminal_capture(state: AppState, request: Request) -> Response {
    let (terminal, _context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    match terminal
        .capture(pane_id.as_str(), pane.tmux_target.as_str())
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_control_status(state: AppState, request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    if let Err(response) = resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        return *response;
    }
    let actor = controller_actor(&context);
    match terminal
        .status(pane_id.as_str(), actor.as_str(), unix_ms())
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_control_acquire(state: AppState, http_request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&http_request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&http_request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&http_request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let request: TerminalControlRequest = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        return *response;
    }
    let actor = controller_actor(&context);
    match terminal
        .acquire(
            pane_id.as_str(),
            actor.as_str(),
            unix_ms(),
            request.takeover,
        )
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_control_heartbeat(state: AppState, request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    if let Err(response) = resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        return *response;
    }
    let actor = controller_actor(&context);
    match terminal
        .heartbeat(pane_id.as_str(), actor.as_str(), unix_ms())
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_control_release(state: AppState, request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    if let Err(response) = resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        return *response;
    }
    let actor = controller_actor(&context);
    match terminal
        .release(pane_id.as_str(), actor.as_str(), unix_ms())
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_input_text(state: AppState, http_request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&http_request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&http_request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&http_request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let request: TerminalTextRequest = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let actor = controller_actor(&context);
    match terminal
        .send_text(
            pane_id.as_str(),
            actor.as_str(),
            pane.tmux_target.as_str(),
            request.sequence,
            request.text.as_str(),
            unix_ms(),
        )
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_input_key(state: AppState, http_request: Request) -> Response {
    let (terminal, context) = match terminal_context(&state, request_session(&http_request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let slug = match path_param(&http_request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&http_request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let request: TerminalKeyRequest = match parse_json_body(&http_request) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let key = match TerminalKey::parse(request.key.as_str()) {
        Ok(value) => value,
        Err(error) => return terminal_error_response(error),
    };
    let actor = controller_actor(&context);
    match terminal
        .send_key(
            pane_id.as_str(),
            actor.as_str(),
            pane.tmux_target.as_str(),
            request.sequence,
            key,
            unix_ms(),
        )
        .await
    {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => terminal_error_response(error),
    }
}

async fn terminal_clipboard_image(state: AppState, request: Request) -> Response {
    use clipboard_image::{
        ChunkOutcome, ClipboardImageError, MAX_CLIPBOARD_IMAGE_CHUNK_BYTES, valid_upload_id,
    };

    let (terminal, context) = match terminal_context(&state, request_session(&request)) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(store) = terminal.clipboard_images.clone() else {
        return json_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "clipboard-image-unavailable",
        );
    };
    let slug = match path_param(&request, "slug") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let pane_id = match path_param(&request, "pane_id") {
        Ok(value) => value.to_owned(),
        Err(response) => return response,
    };
    let _pane = match resolve_pane(&state.cache, slug.as_str(), pane_id.as_str()) {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let actor = controller_actor(&context);
    match terminal
        .is_controller(pane_id.as_str(), actor.as_str(), unix_ms())
        .await
    {
        Ok(true) => {}
        Ok(false) => return json_error_response(StatusCode::CONFLICT, "not-controller"),
        Err(error) => return terminal_error_response(error),
    }

    let headers = HeaderMap::from_web_request(&request);
    let upload_id = match headers.get("x-termdeck-upload-id") {
        Some(id) if valid_upload_id(id) => Some(id.to_owned()),
        Some(_) => return json_error_response(StatusCode::BAD_REQUEST, "invalid-upload-id"),
        None => None,
    };
    let upload_offset = match headers.get("x-termdeck-upload-offset") {
        Some(value) => match value.parse::<u64>() {
            Ok(offset) => Some(offset),
            Err(_) => return json_error_response(StatusCode::BAD_REQUEST, "invalid-upload-offset"),
        },
        None => None,
    };
    let upload_final = match headers.get("x-termdeck-upload-final") {
        Some("1") => Some(true),
        Some("0") => Some(false),
        Some(_) => return json_error_response(StatusCode::BAD_REQUEST, "invalid-upload-final"),
        None => None,
    };
    if upload_id.is_none() && (upload_offset.is_some() || upload_final.is_some()) {
        return json_error_response(StatusCode::BAD_REQUEST, "missing-upload-id");
    }

    if request.body.len() > MAX_CLIPBOARD_IMAGE_CHUNK_BYTES {
        return json_error_response(StatusCode::PAYLOAD_TOO_LARGE, "chunk-too-large");
    }
    let bytes = request.body;
    let now = unix_ms();
    let owner_scope = format!("{}:{}", context.session_id().as_str(), pane_id);

    let outcome = spawn_blocking(move || match upload_id {
        Some(id) => store.append_chunk(
            owner_scope.as_str(),
            id.as_str(),
            upload_offset.unwrap_or(0),
            upload_final.unwrap_or(false),
            bytes.as_ref(),
            now,
        ),
        None => store
            .save_single(bytes.as_ref(), now)
            .map(ChunkOutcome::Complete),
    })
    .await;

    match outcome {
        Ok(ChunkOutcome::Pending { received }) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "schema": "termdeck.clipboard-image.v1",
                "ok": true,
                "received": received,
            }),
        ),
        Ok(ChunkOutcome::Complete(saved)) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "schema": "termdeck.clipboard-image.v1",
                "ok": true,
                "path": saved.path.to_string_lossy(),
                "bytes": saved.bytes,
                "media_type": saved.media_type,
            }),
        ),
        Err(ClipboardImageError::Empty) => {
            json_error_response(StatusCode::BAD_REQUEST, "empty-image")
        }
        Err(ClipboardImageError::UnsupportedFormat) => {
            json_error_response(StatusCode::BAD_REQUEST, "unsupported-image-format")
        }
        Err(ClipboardImageError::TooLarge) => {
            json_error_response(StatusCode::PAYLOAD_TOO_LARGE, "image-too-large")
        }
        Err(ClipboardImageError::InvalidUploadId) => {
            json_error_response(StatusCode::BAD_REQUEST, "invalid-upload-id")
        }
        Err(ClipboardImageError::OffsetMismatch { .. }) => {
            json_error_response(StatusCode::CONFLICT, "upload-offset-mismatch")
        }
        Err(ClipboardImageError::UploadNotFound) => {
            json_error_response(StatusCode::NOT_FOUND, "upload-not-found")
        }
        Err(ClipboardImageError::TooManyUploads) => {
            json_error_response(StatusCode::TOO_MANY_REQUESTS, "too-many-uploads")
        }
        Err(ClipboardImageError::Io(_)) => {
            json_error_response(StatusCode::INTERNAL_SERVER_ERROR, "clipboard-image-failed")
        }
    }
}

fn terminal_error_response(error: TerminalError) -> Response {
    match error {
        TerminalError::Busy => {
            let mut response =
                json_error_response(StatusCode::SERVICE_UNAVAILABLE, "terminal-capacity-reached");
            response.set_header("retry-after", "1");
            response
        }
        TerminalError::Control(termdeck_web_core::ControlError::PaneAlreadyControlled {
            ..
        }) => json_error_response(StatusCode::CONFLICT, "pane-already-controlled"),
        TerminalError::Control(_)
        | TerminalError::NotController
        | TerminalError::InvalidSequence { .. }
        | TerminalError::Indeterminate => {
            json_error_response(StatusCode::CONFLICT, "controller-state-conflict")
        }
        TerminalError::Id(_) | TerminalError::InvalidKey | TerminalError::InputTooLarge { .. } => {
            json_error_response(StatusCode::BAD_REQUEST, "invalid-terminal-request")
        }
        TerminalError::TmuxFailed(_) | TerminalError::TmuxTimeout => {
            json_error_response(StatusCode::BAD_GATEWAY, "tmux-operation-failed")
        }
        TerminalError::OutputTooLarge { .. } => {
            json_error_response(StatusCode::PAYLOAD_TOO_LARGE, "terminal-output-too-large")
        }
        TerminalError::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
            ) =>
        {
            json_error_response(StatusCode::SERVICE_UNAVAILABLE, "tmux-unavailable")
        }
        TerminalError::Utf8(_) | TerminalError::Io(_) | TerminalError::SequenceOverflow => {
            internal_error_response()
        }
    }
}

async fn healthz() -> Response {
    text_response(
        StatusCode::OK,
        "application/json; charset=utf-8",
        Bytes::from_static(b"{\"ok\":true,\"service\":\"termdeck-web\"}\n"),
    )
}

async fn readyz(state: AppState) -> Response {
    let (label, status) = state.cache.readiness(unix_ms());
    let body = format!(
        "{{\"ok\":{},\"state\":\"{label}\"}}\n",
        status == StatusCode::OK
    );
    text_response(status, "application/json; charset=utf-8", Bytes::from(body))
}

async fn not_found(request: Request) -> Response {
    let base_path = request_base_path(&request);
    if !request.method.eq_ignore_ascii_case("GET") && !request.method.eq_ignore_ascii_case("HEAD") {
        return text_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"method not allowed\n"),
        );
    }
    text_response(
        StatusCode::NOT_FOUND,
        "text/html; charset=utf-8",
        Bytes::from(render_not_found_page("", base_path)),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PasswordPage {
    Setup,
    Login,
}

struct PasswordForm {
    password: Zeroizing<String>,
    confirmation: Option<Zeroizing<String>>,
    device_label: String,
}

fn parse_password_form(body: &[u8], page: PasswordPage) -> Result<PasswordForm, ()> {
    if body.is_empty() || body.len() > MAX_AUTH_REQUEST_BYTES {
        return Err(());
    }
    let text = std::str::from_utf8(body).map_err(|_error| ())?;
    let mut password: Option<Zeroizing<String>> = None;
    let mut confirmation: Option<Zeroizing<String>> = None;
    let mut device_label: Option<String> = None;
    let mut fields = 0_usize;
    for field in text.split('&') {
        fields = fields.saturating_add(1);
        if fields > 3 {
            return Err(());
        }
        let (name, encoded) = field.split_once('=').ok_or(())?;
        let value = percent_decode_form(encoded)?;
        match name {
            "password" if password.is_none() => password = Some(value),
            "confirm" if page == PasswordPage::Setup && confirmation.is_none() => {
                confirmation = Some(value);
            }
            "label" if device_label.is_none() => {
                let label = value.as_str().trim();
                if !label.is_empty() {
                    if label.len() > MAX_DEVICE_LABEL_BYTES || label.chars().any(char::is_control) {
                        return Err(());
                    }
                    device_label = Some(label.to_owned());
                }
            }
            _ => return Err(()),
        }
    }
    let password = password.ok_or(())?;
    if password.len() > MAX_OWNER_PASSWORD_BYTES || password.chars().any(char::is_control) {
        return Err(());
    }
    if page == PasswordPage::Setup && password.len() < MIN_OWNER_PASSWORD_BYTES {
        return Err(());
    }
    if let Some(value) = confirmation.as_ref()
        && (value.len() > MAX_OWNER_PASSWORD_BYTES || value.chars().any(char::is_control))
    {
        return Err(());
    }
    if page == PasswordPage::Setup && confirmation.is_none() {
        return Err(());
    }
    Ok(PasswordForm {
        password,
        confirmation,
        device_label: device_label.unwrap_or_else(|| String::from("Browser")),
    })
}

fn password_page_response(
    status: StatusCode,
    page: PasswordPage,
    error: Option<&str>,
    base_path: RequestBasePath,
) -> Response {
    let (title, heading, description, action, autocomplete, confirmation) = match page {
        PasswordPage::Setup => (
            "Set t1000 password",
            "Choose your t1000 password",
            "This password signs in every browser you authorize on your LAN.",
            SETUP_PATH,
            "new-password",
            true,
        ),
        PasswordPage::Login => (
            "Sign in to t1000",
            "Sign in to t1000",
            "Enter the owner password to open this browser session.",
            LOGIN_PATH,
            "current-password",
            false,
        ),
    };
    let mut output = String::with_capacity(2_048);
    output.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#090c12\"><title>");
    escape_html_into(&mut output, title);
    output.push_str("</title><link rel=\"stylesheet\" href=\"");
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"></head><body class=\"auth-page\"><main class=\"auth-main\"><p class=\"auth-brand\"><span class=\"auth-mark\" aria-hidden=\"true\">&gt;_</span>t1000</p><h1>");
    escape_html_into(&mut output, heading);
    output.push_str("</h1><p class=\"subtle\">");
    escape_html_into(&mut output, description);
    output.push_str("</p>");
    if let Some(error) = error {
        output.push_str("<p id=\"auth-error\" class=\"auth-error\" role=\"alert\"><strong>");
        escape_html_into(&mut output, error);
        output.push_str("</strong></p>");
    }
    output.push_str("<form method=\"post\" action=\"");
    escape_html_into(&mut output, action);
    output.push_str("\" autocomplete=\"on\"><label>Password<input name=\"password\" type=\"password\" required autofocus autocomplete=\"");
    escape_html_into(&mut output, autocomplete);
    output.push_str("\" maxlength=\"");
    output.push_str(MAX_OWNER_PASSWORD_BYTES.to_string().as_str());
    output.push('"');
    if error.is_some() {
        output.push_str(" aria-invalid=\"true\" aria-describedby=\"auth-error\"");
    }
    if page == PasswordPage::Setup {
        output.push_str(" minlength=\"");
        output.push_str(MIN_OWNER_PASSWORD_BYTES.to_string().as_str());
        output.push('"');
    }
    output.push_str("></label>");
    if confirmation {
        output.push_str("<label>Confirm password<input name=\"confirm\" type=\"password\" required autocomplete=\"new-password\" minlength=\"");
        output.push_str(MIN_OWNER_PASSWORD_BYTES.to_string().as_str());
        output.push_str("\" maxlength=\"");
        output.push_str(MAX_OWNER_PASSWORD_BYTES.to_string().as_str());
        output.push_str("\"></label>");
    }
    output.push_str("<button type=\"submit\">");
    output.push_str(if page == PasswordPage::Setup {
        "Set password and open t1000"
    } else {
        "Sign in"
    });
    output.push_str("</button></form></main></body></html>");
    let output = html_for_base(prefix_html_template(output), base_path);
    text_response(status, "text/html; charset=utf-8", Bytes::from(output))
}

fn password_capacity_response() -> Response {
    let mut response = json_error_response(StatusCode::SERVICE_UNAVAILABLE, "password-busy");
    response.set_header("retry-after", "1");
    response
}

fn password_error_response(
    error: HttpAuthError,
    page: PasswordPage,
    base_path: RequestBasePath,
) -> Response {
    if let Some(retry_after_ms) = error.retry_after_ms() {
        let mut response = password_page_response(
            StatusCode::TOO_MANY_REQUESTS,
            page,
            Some("Too many attempts. Try again shortly."),
            base_path,
        );
        let seconds = retry_after_ms.div_ceil(1_000).max(1);
        response.set_header("retry-after", seconds.to_string());
        return response;
    }
    match error {
        HttpAuthError::InvalidPassword => password_page_response(
            StatusCode::BAD_REQUEST,
            page,
            Some("Use at least eight characters without control characters."),
            base_path,
        ),
        HttpAuthError::PasswordAlreadyConfigured => redirect_response(LOGIN_PATH),
        HttpAuthError::Unauthenticated => password_page_response(
            StatusCode::UNAUTHORIZED,
            PasswordPage::Login,
            Some("The password was not accepted."),
            base_path,
        ),
        HttpAuthError::RateLimited { .. } => password_capacity_response(),
        HttpAuthError::Auth(_)
        | HttpAuthError::CsrfRejected
        | HttpAuthError::ExpiredSession
        | HttpAuthError::InvalidConfiguration
        | HttpAuthError::LockPoisoned
        | HttpAuthError::MalformedCookie
        | HttpAuthError::MalformedHeader
        | HttpAuthError::Password(_)
        | HttpAuthError::Rate(_)
        | HttpAuthError::Secret(_) => internal_error_response(),
    }
}

fn render_pairing_page(base_path: RequestBasePath) -> String {
    let mut output = String::from(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#090c12\"><title>Recovery pairing · t1000</title><link rel=\"stylesheet\" href=\"",
    );
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"></head><body><main><p class=\"eyebrow\">t1000 recovery</p><h1>Recovery pairing</h1><p class=\"subtle\">Normal browser access uses the owner password. A locally generated recovery invitation may be entered here.</p><form method=\"post\" action=\"/_termdeck/pair\"><label>Recovery invitation<input name=\"invitation\" type=\"password\" required autocomplete=\"off\" maxlength=\"128\"></label><button type=\"submit\">Pair recovery device</button></form></main></body></html>");
    html_for_base(prefix_html_template(output), base_path)
}

#[derive(Serialize)]
struct SessionDto<'a> {
    schema: &'static str,
    session_id: &'a str,
    device_id: &'a str,
    device_label: &'a str,
    created_at_unix_ms: u64,
    expires_at_unix_ms: u64,
}

#[derive(Serialize)]
struct DevicesEnvelopeDto<'a> {
    schema: &'static str,
    devices: Vec<DeviceDto<'a>>,
}

#[derive(Serialize)]
struct DeviceDto<'a> {
    device_id: &'a str,
    label: &'a str,
    created_at_unix_ms: u64,
    revoked_at_unix_ms: Option<u64>,
    current: bool,
}

#[derive(Serialize)]
struct MutationResultDto {
    ok: bool,
    result: &'static str,
}

fn form_content_type(headers: &HeaderMap) -> bool {
    single_header(headers, "content-type").is_some_and(|value| {
        value.split(';').next().is_some_and(|kind| {
            kind.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        })
    })
}

fn parse_pairing_form(body: &[u8]) -> Result<Zeroizing<String>, ()> {
    if body.is_empty() || body.len() > MAX_AUTH_REQUEST_BYTES {
        return Err(());
    }
    let text = std::str::from_utf8(body).map_err(|_error| ())?;
    let mut invitation: Option<Zeroizing<String>> = None;
    for field in text.split('&') {
        let (name, value) = field.split_once('=').ok_or(())?;
        if name != "invitation" || invitation.is_some() {
            return Err(());
        }
        let value = percent_decode_form(value)?;
        if value.is_empty() || value.len() > 128 {
            return Err(());
        }
        invitation = Some(value);
    }
    invitation.ok_or(())
}

fn percent_decode_form(value: &str) -> Result<Zeroizing<String>, ()> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(value.len()));
    let raw = value.as_bytes();
    let mut index = 0_usize;
    while index < raw.len() {
        match raw[index] {
            b'+' => {
                bytes.push(b' ');
                index = index.saturating_add(1);
            }
            b'%' => {
                if index.saturating_add(2) >= raw.len() {
                    return Err(());
                }
                let high = hex_value(raw[index + 1]).ok_or(())?;
                let low = hex_value(raw[index + 2]).ok_or(())?;
                bytes.push((high << 4) | low);
                index = index.saturating_add(3);
            }
            byte if byte.is_ascii() && !byte.is_ascii_control() => {
                bytes.push(byte);
                index = index.saturating_add(1);
            }
            _ => return Err(()),
        }
    }
    let decoded = String::from_utf8(bytes.to_vec()).map_err(|_error| ())?;
    Ok(Zeroizing::new(decoded))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn unsafe_request_metadata_allowed(headers: &HeaderMap, secure: bool) -> bool {
    let Some(host) = single_header(headers, "host") else {
        return false;
    };
    let Some(origin) = single_header(headers, "origin") else {
        return false;
    };
    let expected_prefix = if secure { "https://" } else { "http://" };
    let Some(origin_authority) = origin.strip_prefix(expected_prefix) else {
        return false;
    };
    if origin_authority.contains('/') || !origin_authority.eq_ignore_ascii_case(host) {
        return false;
    }
    let fetch_site = single_header(headers, "sec-fetch-site");
    let fetch_mode = single_header(headers, "sec-fetch-mode");
    fetch_site == Some("same-origin")
        && matches!(fetch_mode, Some("navigate" | "cors" | "same-origin"))
}

fn pairing_error_response(error: HttpAuthError, base_path: RequestBasePath) -> Response {
    if let Some(retry_after_ms) = error.retry_after_ms() {
        let mut response = json_error_response(StatusCode::TOO_MANY_REQUESTS, "rate-limited");
        let seconds = retry_after_ms.div_ceil(1_000).max(1);
        response.set_header("retry-after", seconds.to_string());
        return response;
    }
    match error {
        HttpAuthError::Unauthenticated
        | HttpAuthError::MalformedCookie
        | HttpAuthError::MalformedHeader
        | HttpAuthError::ExpiredSession
        | HttpAuthError::CsrfRejected => text_response(
            StatusCode::UNAUTHORIZED,
            "text/html; charset=utf-8",
            Bytes::from(render_pairing_page(base_path)),
        ),
        HttpAuthError::RateLimited { .. } => {
            json_error_response(StatusCode::TOO_MANY_REQUESTS, "rate-limited")
        }
        HttpAuthError::Auth(_)
        | HttpAuthError::InvalidConfiguration
        | HttpAuthError::InvalidPassword
        | HttpAuthError::LockPoisoned
        | HttpAuthError::Password(_)
        | HttpAuthError::PasswordAlreadyConfigured
        | HttpAuthError::Rate(_)
        | HttpAuthError::Secret(_) => internal_error_response(),
    }
}

fn authentication_error_response(error: HttpAuthError, path: &str) -> Response {
    if let Some(retry_after_ms) = error.retry_after_ms() {
        let mut response = json_error_response(StatusCode::TOO_MANY_REQUESTS, "rate-limited");
        let seconds = retry_after_ms.div_ceil(1_000).max(1);
        response.set_header("retry-after", seconds.to_string());
        return response;
    }
    match error {
        HttpAuthError::CsrfRejected => forbidden_response("CSRF validation failed"),
        HttpAuthError::Unauthenticated
        | HttpAuthError::MalformedCookie
        | HttpAuthError::MalformedHeader
        | HttpAuthError::ExpiredSession => unauthorized_response(path),
        HttpAuthError::RateLimited { .. } => {
            json_error_response(StatusCode::TOO_MANY_REQUESTS, "rate-limited")
        }
        HttpAuthError::Auth(_)
        | HttpAuthError::InvalidConfiguration
        | HttpAuthError::InvalidPassword
        | HttpAuthError::LockPoisoned
        | HttpAuthError::Password(_)
        | HttpAuthError::PasswordAlreadyConfigured
        | HttpAuthError::Rate(_)
        | HttpAuthError::Secret(_) => internal_error_response(),
    }
}

fn unauthorized_response(path: &str) -> Response {
    if path.starts_with("/_termdeck/api/") {
        let mut response = json_error_response(StatusCode::UNAUTHORIZED, "authentication-required");
        response.set_header("www-authenticate", "TermDeckSession");
        response
    } else {
        redirect_response(LOGIN_PATH)
    }
}

fn forbidden_response(_detail: &str) -> Response {
    json_error_response(StatusCode::FORBIDDEN, "request-forbidden")
}

fn bad_request_response(_detail: &str) -> Response {
    json_error_response(StatusCode::BAD_REQUEST, "invalid-request")
}

fn internal_error_response() -> Response {
    json_error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal-error")
}

fn not_found_response(json: bool) -> Response {
    if json {
        json_error_response(StatusCode::NOT_FOUND, "not-found")
    } else {
        text_response(
            StatusCode::NOT_FOUND,
            "text/html; charset=utf-8",
            Bytes::from(render_not_found_page("", RequestBasePath::default())),
        )
    }
}

fn prefix_html_template(mut output: String) -> String {
    let prefix = BASE_PATH_PLACEHOLDER;
    for marker in ["href=\"/", "src=\"/", "action=\"/"] {
        let replacement = format!("{}{prefix}/", &marker[..marker.len() - 1]);
        output = output.replace(marker, replacement.as_str());
    }
    output.replacen(
        "id=\"termdeck-app\"",
        format!("id=\"termdeck-app\" data-termdeck-base=\"{BASE_PATH_PLACEHOLDER}\"").as_str(),
        1,
    )
}

fn html_for_base(template: String, base_path: RequestBasePath) -> String {
    template.replace(BASE_PATH_PLACEHOLDER, base_path.as_str())
}

fn html_bytes_for_base(template: &Bytes, base_path: RequestBasePath) -> Bytes {
    match std::str::from_utf8(template.as_ref()) {
        Ok(value) => Bytes::from(value.replace(BASE_PATH_PLACEHOLDER, base_path.as_str())),
        Err(_) => template.clone(),
    }
}

fn redirect_response(location: &'static str) -> Response {
    let mut response = text_response(
        StatusCode::SEE_OTHER,
        "text/plain; charset=utf-8",
        Bytes::new(),
    );
    response.set_header("location", location);
    response
}

fn json_error_response(status: StatusCode, error: &'static str) -> Response {
    let body = format!("{{\"error\":\"{error}\"}}\n");
    text_response(status, "application/json; charset=utf-8", Bytes::from(body))
}

fn json_response(status: StatusCode, value: &impl Serialize) -> Response {
    match serde_json::to_vec(value) {
        Ok(mut body) => {
            body.push(b'\n');
            text_response(status, "application/json; charset=utf-8", Bytes::from(body))
        }
        Err(_error) => internal_error_response(),
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name);
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    Some(first)
}

fn host_is_allowed(headers: &HeaderMap) -> bool {
    let Some(host) = single_header(headers, "host") else {
        return false;
    };
    loopback_authority(host)
}

fn origin_matches_host_when_present(headers: &HeaderMap) -> bool {
    if !headers.contains_key("origin") {
        return true;
    }
    let Some(origin) = single_header(headers, "origin") else {
        return false;
    };
    let Some(host) = single_header(headers, "host") else {
        return false;
    };
    let Some(authority) = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
    else {
        return false;
    };
    !authority.contains('/')
        && authority.eq_ignore_ascii_case(host)
        && loopback_authority(authority)
}

fn loopback_authority(authority: &str) -> bool {
    if authority.is_empty()
        || authority
            .as_bytes()
            .iter()
            .any(|byte| byte.is_ascii_whitespace() || matches!(*byte, b'/' | b'@'))
    {
        return false;
    }
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let Some((host, suffix)) = rest.split_once(']') else {
            return false;
        };
        if !suffix.is_empty() {
            let Some(port) = suffix.strip_prefix(':') else {
                return false;
            };
            if port.parse::<u16>().is_err() {
                return false;
            }
        }
        host
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() || host.contains(':') || port.parse::<u16>().is_err() {
            return false;
        }
        host
    } else {
        authority
    };
    host.eq_ignore_ascii_case("localhost")
        || IpAddr::from_str(host).is_ok_and(|address| address.is_loopback())
}

trait MissingStatus {
    fn with_status_if_missing(self, cache: &SnapshotCache, slug: &str, json: bool) -> Response;
}

impl MissingStatus for Response {
    fn with_status_if_missing(
        mut self,
        cache: &SnapshotCache,
        slug: &str,
        _json: bool,
    ) -> Response {
        match cache.availability(unix_ms()) {
            CacheAvailability::Ready(publication)
            | CacheAvailability::Degraded {
                snapshot: publication,
                ..
            } => {
                if !publication.windows.contains_key(slug) {
                    self.status = StatusCode::NOT_FOUND;
                }
            }
            CacheAvailability::Expired | CacheAvailability::Unavailable => {}
        }
        self
    }
}

fn snapshot_json_response(
    headers: &HeaderMap,
    cache: &SnapshotCache,
    select: impl FnOnce(&RenderedSnapshot) -> Option<(Bytes, Option<Bytes>, &str)>,
    missing_body: &'static [u8],
) -> Response {
    let accepts_gzip = headers.get("accept-encoding").is_some_and(|accept| {
        negotiate_encoding(Some(accept), &[ContentEncoding::Gzip]) == Some(ContentEncoding::Gzip)
    });
    match cache.availability(unix_ms()) {
        CacheAvailability::Ready(publication) => match select(&publication) {
            Some((body, body_gzip, etag_str)) => {
                if header_matches_etag(headers, etag_str) {
                    let mut response = Response::empty(StatusCode::NOT_MODIFIED);
                    response.set_header("etag", etag_str);
                    response.set_header("vary", "Accept-Encoding");
                    return response;
                }
                let mut response = if accepts_gzip && let Some(gzip) = body_gzip {
                    let mut resp =
                        text_response(StatusCode::OK, "application/json; charset=utf-8", gzip);
                    resp.set_header("content-encoding", "gzip");
                    resp
                } else {
                    text_response(StatusCode::OK, "application/json; charset=utf-8", body)
                };
                response.set_header("etag", etag_str);
                response.set_header("vary", "Accept-Encoding");
                response
            }
            None => text_response(
                StatusCode::OK,
                "application/json; charset=utf-8",
                Bytes::from_static(missing_body),
            ),
        },
        CacheAvailability::Degraded { snapshot, error } => {
            let selected = select(&snapshot);
            let mut response = match selected {
                Some((_, Some(gzip), _)) if accepts_gzip => {
                    let mut resp =
                        text_response(StatusCode::OK, "application/json; charset=utf-8", gzip);
                    resp.set_header("content-encoding", "gzip");
                    resp
                }
                Some((body, _, _)) => {
                    text_response(StatusCode::OK, "application/json; charset=utf-8", body)
                }
                None => text_response(
                    StatusCode::OK,
                    "application/json; charset=utf-8",
                    Bytes::from_static(missing_body),
                ),
            };
            response.set_header("vary", "Accept-Encoding");
            response.set_header("x-termdeck-stale", "1");
            let _error_detail = error;
            response.set_header("warning", "199 termdeck \"snapshot refresh failed\"");
            response
        }
        CacheAvailability::Expired => text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json; charset=utf-8",
            Bytes::from_static(b"{\"error\":\"snapshot-stale-expired\"}\n"),
        ),
        CacheAvailability::Unavailable => text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json; charset=utf-8",
            Bytes::from_static(b"{\"error\":\"snapshot-unavailable\"}\n"),
        ),
    }
}

fn publication_response(
    cache: &SnapshotCache,
    select: impl FnOnce(&RenderedSnapshot) -> (&'static str, Bytes),
) -> Response {
    match cache.availability(unix_ms()) {
        CacheAvailability::Ready(publication) => {
            let (content_type, body) = select(&publication);
            text_response(StatusCode::OK, content_type, body)
        }
        CacheAvailability::Degraded { snapshot, error } => {
            let (content_type, body) = select(&snapshot);
            let mut response = text_response(StatusCode::OK, content_type, body);
            response.set_header("x-termdeck-stale", "1");
            let _error_detail = error;
            response.set_header("warning", "199 termdeck \"snapshot refresh failed\"");
            response
        }
        CacheAvailability::Expired => text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json; charset=utf-8",
            Bytes::from_static(b"{\"error\":\"snapshot-stale-expired\"}\n"),
        ),
        CacheAvailability::Unavailable => text_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "application/json; charset=utf-8",
            Bytes::from_static(b"{\"error\":\"snapshot-unavailable\"}\n"),
        ),
    }
}

fn text_response(status: StatusCode, content_type: &'static str, body: Bytes) -> Response {
    let mut response = Response::new(status, body);
    response.set_header("content-type", content_type);
    response
}

#[derive(Serialize)]
struct HostDto<'a> {
    schema: &'static str,
    host_id: &'a str,
    owner_id: &'a str,
    revision: u64,
    revision_text: String,
    generated_at_unix_ms: u64,
    total_panes: usize,
    windows: Vec<WindowDto<'a>>,
}

#[derive(Serialize)]
struct WindowEnvelopeDto<'a> {
    schema: &'static str,
    revision: u64,
    revision_text: String,
    generated_at_unix_ms: u64,
    window: WindowDto<'a>,
}

#[derive(Serialize)]
struct WindowDto<'a> {
    id: &'a str,
    name: &'a str,
    slug: &'a str,
    path: String,
    active_pane_id: Option<&'a str>,
    panes: Vec<PaneDto<'a>>,
}

#[derive(Serialize)]
struct PaneDto<'a> {
    id: &'a str,
    session_id: Option<&'a str>,
    title: &'a str,
    cwd: &'a str,
    status: &'static str,
    pinned: bool,
    /// The title follows the working directory until the user names the tab.
    automatic_title: bool,
    tmux_target: Option<&'a str>,
    controller: Option<ControllerDto<'a>>,
}

#[derive(Serialize)]
struct ControllerDto<'a> {
    device_id: &'a str,
    epoch: u64,
    expires_at_unix_ms: u64,
}

fn host_dto(snapshot: &HostSnapshot) -> HostDto<'_> {
    HostDto {
        schema: "termdeck.host-snapshot.v1",
        host_id: snapshot.host_id().as_str(),
        owner_id: snapshot.owner_id().as_str(),
        revision: snapshot.revision(),
        revision_text: snapshot.revision().to_string(),
        generated_at_unix_ms: snapshot.generated_at_unix_ms(),
        total_panes: snapshot.total_panes(),
        windows: snapshot.windows().iter().map(window_dto).collect(),
    }
}

fn window_dto(window: &WindowSnapshot) -> WindowDto<'_> {
    WindowDto {
        id: window.id().as_str(),
        name: window.name(),
        slug: window.route().slug(),
        path: window.route().path(),
        active_pane_id: window
            .active_pane_id()
            .map(termdeck_web_core::PaneId::as_str),
        panes: window.panes().iter().map(pane_dto).collect(),
    }
}

fn pane_dto(pane: &PaneSnapshot) -> PaneDto<'_> {
    PaneDto {
        id: pane.id().as_str(),
        session_id: pane.session_id().map(termdeck_web_core::SessionId::as_str),
        title: pane.title(),
        cwd: pane.cwd(),
        status: pane_status_name(pane.status()),
        pinned: pane.pinned(),
        automatic_title: pane.automatic_title(),
        tmux_target: pane.tmux_target(),
        controller: pane.controller().map(controller_dto),
    }
}

fn controller_dto(controller: &ControllerView) -> ControllerDto<'_> {
    ControllerDto {
        device_id: controller.device_id().as_str(),
        epoch: controller.epoch(),
        expires_at_unix_ms: controller.expires_at_unix_ms(),
    }
}

fn pane_status_name(status: PaneStatus) -> &'static str {
    match status {
        PaneStatus::New => "new",
        PaneStatus::Running => "running",
        PaneStatus::Paused => "paused",
        PaneStatus::Missing => "missing",
        PaneStatus::RecoveryPending => "recovery-pending",
        PaneStatus::StartError => "start-error",
        PaneStatus::Dead => "dead",
        PaneStatus::Stopped => "stopped",
        PaneStatus::Archived => "archived",
        PaneStatus::Unknown => "unknown",
    }
}

fn render_homepage(
    snapshot: &HostSnapshot,
    tmux_warning: Option<&str>,
) -> Result<String, ServerError> {
    let mut output = String::with_capacity(8_192 + snapshot.total_panes().saturating_mul(32));
    output.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#090c12\"><title>t1000</title><link rel=\"stylesheet\" href=\"");
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"><script defer src=\"");
    output.push_str(client_files_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(accounts_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(codex_palette_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(workspace_ui_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(window_home_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_copy_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_scroll_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_session_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(app_js_asset().href.as_str());
    output.push_str("\"></script></head><body><main id=\"termdeck-app\" aria-busy=\"false\" data-termdeck-page=\"home\"><header class=\"host-header\"><p class=\"eyebrow\">t1000 host</p><h1>Windows</h1><p class=\"subtle\">");
    output.push_str(&snapshot.windows().len().to_string());
    output.push_str(" windows · ");
    output.push_str(&snapshot.total_panes().to_string());
    output.push_str(" visible panes · revision ");
    output.push_str(&snapshot.revision().to_string());
    output.push_str(
        "</p><p class=\"identity\">Open any window to work with its live terminals.</p></header>",
    );
    if tmux_warning.is_some() {
        output.push_str("<div class=\"notice\">tmux inventory is temporarily unavailable; registry status is shown without claiming live-process certainty.</div>");
    }
    output.push_str("<section class=\"grid\" aria-label=\"t1000 windows\">");
    for window in snapshot.windows() {
        let running = window
            .panes()
            .iter()
            .filter(|pane| pane.status() == PaneStatus::Running)
            .count();
        output.push_str("<a class=\"card\" href=\"");
        output.push_str(window.route().path().as_str());
        output.push_str("\"><span class=\"card-title\">");
        escape_html_into(&mut output, window.name());
        output.push_str("</span><span class=\"card-meta\">");
        output.push_str(&window.panes().len().to_string());
        output.push_str(" panes · ");
        output.push_str(&running.to_string());
        output.push_str(" running</span><span class=\"identity\">Window ");
        escape_html_into(&mut output, window.id().as_str());
        output.push_str("</span><code>");
        output.push_str(window.route().path().as_str());
        output.push_str("</code></a>");
    }
    if snapshot.windows().is_empty() {
        output.push_str(
            "<div class=\"empty\">No remembered t1000 windows are currently available.</div>",
        );
    }
    output.push_str("</section><noscript><div class=\"notice\">Window navigation remains available; live refresh and terminal control require JavaScript.</div></noscript><footer class=\"footer-row\"><a class=\"footer-link\" href=\"/_termdeck/api/v1/snapshot\">Versioned JSON</a><p class=\"refresh-state\">Server-rendered snapshot</p></footer></main></body></html>");
    let output = prefix_html_template(output);
    ensure_response_bound(output.len())?;
    Ok(output)
}

fn render_window_page(
    snapshot: &HostSnapshot,
    window: &WindowSnapshot,
    tmux_warning: Option<&str>,
) -> Result<String, ServerError> {
    let mut output = String::with_capacity(8_192 + window.panes().len().saturating_mul(512));
    output.push_str("<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#090c12\"><title>");
    escape_html_into(&mut output, window.name());
    output.push_str(" · t1000</title><link rel=\"stylesheet\" href=\"");
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"><link rel=\"stylesheet\" href=\"");
    output.push_str(terminal_css_asset().href.as_str());
    output.push_str("\"><script defer src=\"");
    output.push_str(terminal_js_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(client_files_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(accounts_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(codex_palette_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(workspace_ui_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_copy_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_scroll_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(terminal_session_asset().href.as_str());
    output.push_str("\"></script><script defer src=\"");
    output.push_str(app_js_asset().href.as_str());
    output.push_str("\"></script></head><body><main id=\"termdeck-app\" aria-busy=\"false\" data-termdeck-page=\"window\" data-termdeck-slug=\"");
    escape_html_into(&mut output, window.route().slug());
    if let Some(initial_pane) = window
        .active_pane_id()
        .or_else(|| window.panes().first().map(PaneSnapshot::id))
    {
        output.push_str("\" data-termdeck-pane=\"");
        escape_html_into(&mut output, initial_pane.as_str());
    }
    output.push_str("\"><nav class=\"page-nav\"><a class=\"back-link\" href=\"/\">← All windows</a></nav><header class=\"host-header\"><p class=\"eyebrow\">t1000 window</p><h1>");
    escape_html_into(&mut output, window.name());
    output.push_str("</h1><p class=\"subtle\">");
    output.push_str(&window.panes().len().to_string());
    output.push_str(" visible panes · revision ");
    output.push_str(&snapshot.revision().to_string());
    output.push_str("</p><p class=\"identity\">Window ");
    escape_html_into(&mut output, window.id().as_str());
    output.push_str(" · ");
    output.push_str(window.route().path().as_str());
    output.push_str("</p></header>");
    if tmux_warning.is_some() {
        output.push_str("<div class=\"notice\">Live tmux observation is degraded; no process state has been changed.</div>");
    }
    output.push_str("<section class=\"panes\" aria-label=\"Terminal panes\">");
    if window.panes().is_empty() {
        output.push_str(
            "<div class=\"empty\">This remembered window currently has no visible panes.</div>",
        );
    }
    for pane in window.panes() {
        output.push_str("<a class=\"pane pane-link\" href=\"/");
        output.push_str(window.route().slug());
        output.push_str("/t/");
        append_percent_encoded_path_segment(&mut output, pane.id().as_str());
        output.push_str("\"><div class=\"pane-main\"><h2>");
        escape_html_into(&mut output, pane.title());
        output.push_str("</h2><p class=\"path\">");
        escape_html_into(&mut output, pane.cwd());
        output.push_str("</p><p class=\"identity\">Pane ");
        escape_html_into(&mut output, pane.id().as_str());
        if let Some(session_id) = pane.session_id() {
            output.push_str(" · session ");
            escape_html_into(&mut output, session_id.as_str());
        }
        output.push_str("</p></div><div class=\"pane-aside\"><span class=\"status status-");
        output.push_str(pane_status_name(pane.status()));
        output.push_str("\">");
        output.push_str(pane_status_name(pane.status()));
        output.push_str("</span><span class=\"mode\">Open terminal</span>");
        output.push_str("</div></a>");
    }
    output.push_str("</section><noscript><div class=\"notice\">Pane navigation remains available; live refresh and terminal control require JavaScript.</div></noscript><footer class=\"footer-row\"><a class=\"footer-link\" href=\"/_termdeck/api/v1/windows/");
    output.push_str(window.route().slug());
    output.push_str("\">Versioned JSON</a><p class=\"refresh-state\">Server-rendered snapshot</p></footer></main></body></html>");
    let output = prefix_html_template(output);
    ensure_response_bound(output.len())?;
    Ok(output)
}

fn render_not_found_page(slug: &str, base_path: RequestBasePath) -> String {
    let mut output = String::from(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1,viewport-fit=cover\"><meta name=\"theme-color\" content=\"#090c12\"><title>Not found · t1000</title><link rel=\"stylesheet\" href=\"",
    );
    output.push_str(app_css_asset().href.as_str());
    output.push_str("\"></head><body><main><h1>Window not found</h1><p class=\"subtle\">No mirrored t1000 window owns this route");
    if !slug.is_empty() {
        output.push_str(": <code>/");
        escape_html_into(&mut output, slug);
        output.push_str("</code>");
    }
    output.push_str(".</p><p><a href=\"/\">Return to all windows</a></p></main></body></html>");
    html_for_base(prefix_html_template(output), base_path)
}

fn append_percent_encoded_path_segment(output: &mut String, value: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            output.push(char::from(byte));
        } else {
            output.push('%');
            output.push(char::from(HEX[usize::from(byte >> 4)]));
            output.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
}

fn escape_html_into(output: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            _ => output.push(character),
        }
    }
}

fn ensure_response_bound(actual: usize) -> Result<(), ServerError> {
    if actual > MAX_RENDERED_RESPONSE_BYTES {
        return Err(ServerError::ResponseTooLarge {
            actual,
            maximum: MAX_RENDERED_RESPONSE_BYTES,
        });
    }
    Ok(())
}

#[derive(Debug)]
struct TmuxCandidate {
    session_name: String,
    pane_id: String,
    dead: bool,
    window_active: bool,
    pane_active: bool,
    current_path: String,
}

async fn load_tmux_inventory(
    executable: &Path,
    command_timeout: Duration,
) -> Result<TmuxInventory, ServerError> {
    let cx = current_cx();
    let mut command = tmux_runtime::command(executable).await?;
    command
        .arg("list-panes")
        .arg("-a")
        .arg("-F")
        .arg("#{session_name}\t#{pane_id}\t#{pane_dead}\t#{window_active}\t#{pane_active}\t#{pane_current_path}")
        .kill_on_drop(true);
    let output = timeout(wall_now(), command_timeout, command.output_async(&cx))
        .await
        .map_err(|_| ServerError::TmuxTimeout)?
        .map_err(|error| ServerError::Io(std::io::Error::other(error.to_string())))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(ServerError::TmuxFailed(
            detail.trim().chars().take(512).collect(),
        ));
    }
    if output.stdout.len() > MAX_TMUX_OUTPUT_BYTES {
        return Err(ServerError::TmuxOutputTooLarge(output.stdout.len()));
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| ServerError::MalformedTmuxRow(String::from("non-UTF-8 output")))?;
    let mut grouped: BTreeMap<String, Vec<TmuxCandidate>> = BTreeMap::new();
    for (index, line) in text.lines().enumerate() {
        if index >= MAX_TMUX_ROWS {
            return Err(ServerError::TooManyTmuxRows(index + 1));
        }
        let mut fields = line.splitn(6, '\t');
        let candidate = TmuxCandidate {
            session_name: required_field(&mut fields, line)?.to_owned(),
            pane_id: required_field(&mut fields, line)?.to_owned(),
            dead: parse_tmux_bool(required_field(&mut fields, line)?, line)?,
            window_active: parse_tmux_bool(required_field(&mut fields, line)?, line)?,
            pane_active: parse_tmux_bool(required_field(&mut fields, line)?, line)?,
            current_path: required_field(&mut fields, line)?.to_owned(),
        };
        grouped
            .entry(candidate.session_name.clone())
            .or_default()
            .push(candidate);
    }
    let mut inventory = TmuxInventory::complete();
    for (session_name, mut candidates) in grouped {
        candidates.sort_by(|left, right| {
            (
                !left.window_active,
                !left.pane_active,
                left.pane_id.as_str(),
            )
                .cmp(&(
                    !right.window_active,
                    !right.pane_active,
                    right.pane_id.as_str(),
                ))
        });
        let Some(selected) = candidates.into_iter().next() else {
            continue;
        };
        inventory.insert(
            session_name,
            TmuxPaneState::new(
                termdeck_web_core::PaneId::new(selected.pane_id)?,
                selected.current_path,
                selected.dead,
            )?,
        )?;
    }
    Ok(inventory)
}

fn required_field<'a>(
    fields: &mut impl Iterator<Item = &'a str>,
    line: &str,
) -> Result<&'a str, ServerError> {
    fields
        .next()
        .ok_or_else(|| ServerError::MalformedTmuxRow(line.chars().take(256).collect()))
}

fn parse_tmux_bool(value: &str, line: &str) -> Result<bool, ServerError> {
    match value {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => Err(ServerError::MalformedTmuxRow(
            line.chars().take(256).collect(),
        )),
    }
}

async fn wait_for_shutdown_signal() {
    let sigint_stream = asupersync::signal::sigint();
    let sigterm_stream = asupersync::signal::sigterm();
    match (sigint_stream, sigterm_stream) {
        (Ok(mut int_sig), Ok(mut term_sig)) => {
            let mut int_fut = pin!(int_sig.recv());
            let mut term_fut = pin!(term_sig.recv());
            std::future::poll_fn(|cx| {
                if int_fut.as_mut().poll(cx).is_ready() || term_fut.as_mut().poll(cx).is_ready() {
                    Poll::Ready(())
                } else {
                    Poll::Pending
                }
            })
            .await;
        }
        (Ok(mut sig), Err(_)) | (Err(_), Ok(mut sig)) => {
            let _ = sig.recv().await;
        }
        (Err(error), Err(_)) => {
            eprintln!("t1000 web shutdown signal failed: {error}");
            std::future::pending::<()>().await;
        }
    }
}

fn next_value(
    arguments: &mut impl Iterator<Item = OsString>,
    option: &'static str,
) -> Result<String, ServerError> {
    arguments
        .next()
        .ok_or(ServerError::MissingArgumentValue(option))?
        .into_string()
        .map_err(|_| ServerError::NonUtf8Argument)
}

fn parse_socket(value: &str) -> Result<SocketAddr, ServerError> {
    SocketAddr::from_str(value).map_err(|_| ServerError::InvalidSocket(value.to_owned()))
}

fn parse_u64(value: &str, option: &'static str) -> Result<u64, ServerError> {
    value.parse().map_err(|_| ServerError::InvalidNumber {
        option,
        value: value.to_owned(),
    })
}

fn parse_usize(value: &str, option: &'static str) -> Result<usize, ServerError> {
    value.parse().map_err(|_| ServerError::InvalidNumber {
        option,
        value: value.to_owned(),
    })
}

fn unix_ms() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

fn duration_ms(duration: Duration) -> Result<u64, ServerError> {
    u64::try_from(duration.as_millis()).map_err(|_| ServerError::NumericOverflow)
}

#[cfg(test)]
mod recovery_context_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "termdeck-recovery-context-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap_or_else(|error| panic!("fixture creation: {error}"));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .unwrap_or_else(|error| panic!("fixture permissions: {error}"));
            Self(path)
        }
        fn helper(&self, body: &str) -> PathBuf {
            let path = self.0.join("observe-fixture.py");
            fs::write(&path, format!("#!/usr/bin/python3\n{body}\n"))
                .unwrap_or_else(|error| panic!("fixture helper: {error}"));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .unwrap_or_else(|error| panic!("fixture helper permissions: {error}"));
            path
        }
        fn capture(&self, helper: PathBuf) -> RecoveryContextRefresh {
            RecoveryContextRefresh {
                executable: helper,
                database: self.0.join("sessions.sqlite3"),
                cursor: Arc::new(AtomicUsize::new(0)),
                command_timeout: Duration::from_secs(1),
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _removed = fs::remove_dir_all(&self.0);
        }
    }
    fn run<F: std::future::Future<Output = ()>>(future: F) {
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .unwrap_or_else(|error| panic!("fixture runtime: {error}"));
        runtime.block_on(future);
    }
    const RESPONSE: &str = "print('{\"schema_version\":\"termdeck.recovery-context-refresh.v1\",\"enabled\":true,\"selected\":1,\"updated\":1,\"next_cursor\":7}')";

    #[test]
    fn recovery_context_absent_or_partial_activation_has_no_capture_hook() {
        let config = match ServerConfig::parse_with_home(
            Vec::<OsString>::new(),
            PathBuf::from("/owned-fixture"),
        ) {
            Ok(ConfigAction::Run(config)) => config,
            _ => panic!("fixture configuration did not return a server"),
        };
        assert!(RecoveryContextRefresh::configured(&config, None, None).is_none());
        assert!(
            RecoveryContextRefresh::configured(&config, Some("/owned/manifest".into()), None)
                .is_none()
        );
        assert!(
            RecoveryContextRefresh::configured(
                &config,
                Some("relative".into()),
                Some("a".repeat(64).into())
            )
            .is_none()
        );
        assert!(
            RecoveryContextRefresh::configured(
                &config,
                Some("/owned/manifest".into()),
                Some("a".repeat(64).into())
            )
            .is_some()
        );
    }

    #[test]
    fn recovery_context_runs_bounded_shared_cli_and_retains_cursor() {
        let fixture = Fixture::new();
        let record = fixture.0.join("argv.json");
        let helper = fixture.helper(&format!(
            "import json,sys\nfrom pathlib import Path\nPath({:?}).write_text(json.dumps(sys.argv[1:]))\n{RESPONSE}",
            record.to_string_lossy()
        ));
        let capture = fixture.capture(helper);
        run(async {
            assert!(capture.observe().await.is_ok());
        });
        let arguments: Vec<String> = serde_json::from_slice(
            &fs::read(record).unwrap_or_else(|error| panic!("fixture argv read: {error}")),
        )
        .unwrap_or_else(|error| panic!("fixture argv parse: {error}"));
        assert_eq!(
            arguments,
            vec![
                "observe-recovery-context",
                "--db",
                capture
                    .database
                    .to_str()
                    .unwrap_or_else(|| panic!("fixture path utf8")),
                "--cursor",
                "0",
                "--limit",
                "1"
            ]
        );
        assert_eq!(capture.cursor.load(Ordering::Relaxed), 7);
    }

    #[test]
    fn recovery_context_timeout_and_oversize_leave_cursor_and_reap_owned_child() {
        let fixture = Fixture::new();
        let pid_path = fixture.0.join("pid");
        for body in ["import time; time.sleep(5)", "print('x'*5000)"] {
            let _ = fs::remove_file(&pid_path);
            let helper = fixture.helper(&format!(
                "import os\nwith open({:?}, 'w') as f:\n    f.write(str(os.getpid()))\n{body}",
                pid_path.to_string_lossy()
            ));
            let mut capture = fixture.capture(helper);
            capture.command_timeout = Duration::from_millis(500);
            run(async {
                assert!(capture.observe().await.is_err());
            });
            assert_eq!(capture.cursor.load(Ordering::Relaxed), 0);
            let pid = fs::read_to_string(&pid_path)
                .unwrap_or_else(|error| panic!("fixture pid: {error}"));
            assert!(!Path::new("/proc").join(pid).exists());
        }
    }

    #[test]
    fn recovery_context_refresh_tick_never_overlaps_observers() {
        let fixture = Fixture::new();
        let calls = fixture.0.join("calls");
        let helper = fixture.helper(&format!(
            "import time\nwith open({:?}, 'a') as f:\n    f.write('1\\n')\ntime.sleep(0.1)\n{RESPONSE}",
            calls.to_string_lossy()
        ));
        let capture = fixture.capture(helper);
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .unwrap_or_else(|error| panic!("fixture runtime: {error}"));
        let handle = runtime.handle();
        runtime.block_on(async {
            let mut job: Option<JoinHandle<()>> = None;
            capture.refresh_tick(&mut job, &handle);
            capture.refresh_tick(&mut job, &handle);
            assert!(job.is_some());
            if let Some(running) = job {
                running.await;
            }
            assert_eq!(capture.cursor.load(Ordering::Relaxed), 7);
            let call_log = fs::read_to_string(&calls)
                .unwrap_or_else(|error| panic!("fixture calls read: {error}"));
            assert_eq!(call_log.lines().count(), 1);
        });
    }

    #[test]
    fn recovery_context_existing_periodic_mirror_loop_triggers_observation() {
        let fixture = Fixture::new();
        let marker = fixture.0.join("captured");
        let helper = fixture.helper(&format!(
            "from pathlib import Path\nPath({:?}).write_text('observed')\n{RESPONSE}",
            marker.to_string_lossy()
        ));
        let capture = fixture.capture(helper);
        fs::write(&capture.database, b"")
            .unwrap_or_else(|error| panic!("fixture database: {error}"));
        let mirror = ReadOnlyStateMirror::new(
            &capture.database,
            HostId::new("fixture").unwrap_or_else(|error| panic!("fixture host: {error}")),
            OwnerId::new("fixture").unwrap_or_else(|error| panic!("fixture owner: {error}")),
        )
        .unwrap_or_else(|error| panic!("fixture mirror: {error}"));
        let engine = RefreshEngine {
            mirror: Arc::new(Mutex::new(mirror)),
            cache: SnapshotCache::new(Duration::from_secs(1))
                .unwrap_or_else(|error| panic!("fixture cache: {error}")),
            tmux_executable: PathBuf::from("/absent-fixture-tmux"),
            tmux_timeout: Duration::from_millis(10),
            recovery_context: Some(capture),
            refresh_lock: Arc::new(Semaphore::new(1)),
            activity: RefreshActivity::default(),
        };
        let runtime = RuntimeBuilder::current_thread()
            .build()
            .unwrap_or_else(|error| panic!("fixture runtime: {error}"));
        let handle = runtime.handle();
        runtime.block_on(async {
            let stop = Arc::new(ShutdownFlag::new());
            let job = handle.spawn(engine.run_periodic(
                Duration::from_millis(20),
                handle.clone(),
                Arc::clone(&stop),
            ));
            assert!(
                timeout(wall_now(), Duration::from_secs(1), async {
                    while !marker.exists() {
                        sleep(wall_now(), Duration::from_millis(10)).await;
                    }
                })
                .await
                .is_ok()
            );
            stop.trigger();
            assert!(
                timeout(wall_now(), Duration::from_secs(1), job)
                    .await
                    .is_ok()
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::auth_http::HeaderMap;
    use super::{
        APP_CSS, APP_JS, AppState, CLIENT_FILES_JS, CLIENT_FILES_PATH, CODEX_PALETTE_JS,
        CODEX_PALETTE_PATH, CONTENT_SECURITY_POLICY, CacheAvailability, ConfigAction,
        EXTERNAL_BASE_PATH, FORWARDED_HOST_HEADER, FORWARDED_PREFIX_HEADER, FORWARDED_PROTO_HEADER,
        FRONTEND_CSS_PATH, FRONTEND_JS_PATH, MAX_FRONTEND_ASSET_BYTES, MAX_PASSWORD_OPERATIONS,
        MISDIRECTED_REQUEST, RefreshActivity, RenderedSnapshot, ServerConfig, ServerError,
        SnapshotCache, TERMINAL_COPY_JS, TERMINAL_COPY_PATH, TERMINAL_JS, TERMINAL_JS_PATH,
        TERMINAL_SCROLL_JS, TERMINAL_SCROLL_PATH, TERMINAL_SESSION_JS, TERMINAL_SESSION_PATH,
        WINDOW_HOME_JS, WINDOW_HOME_PATH, WORKSPACE_UI_JS, WORKSPACE_UI_PATH, app_js_asset,
        build_router, should_enable_websocket_deflate, supports_permessage_deflate, unix_ms,
    };
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::sync::Semaphore;
    use asupersync::web::extract::Request;
    use asupersync::web::{Response, Router, StatusCode};
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;
    use termdeck_web_core::{
        HostId, HostSnapshot, OwnerId, PaneId, PaneSnapshot, PaneStatus, SessionId, WindowId,
        WindowRoute, WindowSnapshot,
    };

    fn runtime() -> Runtime {
        match RuntimeBuilder::current_thread().build() {
            Ok(value) => value,
            Err(error) => panic!("could not create test runtime: {error}"),
        }
    }

    fn id<T>(result: Result<T, termdeck_web_core::IdError>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("invalid test id: {error}"),
        }
    }

    fn test_snapshot(generated_at_unix_ms: u64) -> HostSnapshot {
        test_snapshot_with_revision(generated_at_unix_ms, 42)
    }

    fn test_snapshot_with_revision(generated_at_unix_ms: u64, revision: u64) -> HostSnapshot {
        let window_id = id(WindowId::new("window-random"));
        let route = match WindowRoute::restored(window_id.clone(), "random") {
            Ok(value) => value,
            Err(error) => panic!("invalid test route: {error}"),
        };
        let pane = match PaneSnapshot::new(
            id(PaneId::new("session-one")),
            Some(id(SessionId::new("session-one"))),
            "Shell <unsafe>",
            "/tmp/&work",
            PaneStatus::Running,
            Some(String::from("%1")),
            None,
        ) {
            Ok(value) => value,
            Err(error) => panic!("invalid test pane: {error}"),
        };
        let window =
            match WindowSnapshot::new(window_id, "Random & Research", route, vec![pane], None) {
                Ok(value) => value,
                Err(error) => panic!("invalid test window: {error}"),
            };
        match HostSnapshot::new(
            id(HostId::new("host-test")),
            id(OwnerId::new("owner-test")),
            revision,
            generated_at_unix_ms,
            vec![window],
        ) {
            Ok(value) => value,
            Err(error) => panic!("invalid test snapshot: {error}"),
        }
    }

    fn state(max_stale_ms: u64, generated_at_unix_ms: u64) -> AppState {
        let cache = match SnapshotCache::new(Duration::from_millis(max_stale_ms)) {
            Ok(value) => value,
            Err(error) => panic!("could not create cache: {error}"),
        };
        let rendered = match RenderedSnapshot::new(test_snapshot(generated_at_unix_ms), None) {
            Ok(value) => value,
            Err(error) => panic!("could not render snapshot: {error}"),
        };
        if let Err(error) = cache.publish(rendered) {
            panic!("could not publish snapshot: {error}");
        }
        AppState {
            cache,
            request_slots: Arc::new(Semaphore::new(64)),
            password_slots: Arc::new(Semaphore::new(MAX_PASSWORD_OPERATIONS)),
            auth: None,
            terminal: None,
            tab_actions: None,
            refresh: None,
            activity: RefreshActivity::default(),
            runtime: None,
        }
    }

    fn request(method: &str, uri: &str, host: &str) -> Request {
        let (path, query) = match uri.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (uri, None),
        };
        let mut req = Request::new(method, path).with_header("host", host);
        if let Some(q) = query {
            req = req.with_query(q);
        }
        req
    }

    fn prefixed_request(method: &str, uri: &str) -> Request {
        request(method, uri, "127.0.0.1:7391")
            .with_header(FORWARDED_PREFIX_HEADER, EXTERNAL_BASE_PATH)
            .with_header(FORWARDED_PROTO_HEADER, "https")
            .with_header(FORWARDED_HOST_HEADER, "maxchat.semiotech.org")
    }

    async fn call(router: &Router, req: Request) -> Response {
        let cx = super::current_cx();
        router.handle_with_cx(&cx, req).await
    }

    fn body_text(response: Response) -> String {
        match String::from_utf8(response.body.to_vec()) {
            Ok(value) => value,
            Err(error) => panic!("response was not UTF-8: {error}"),
        }
    }

    #[test]
    fn homepage_and_direct_window_route_render_escaped_state() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let home = call(&router, request("GET", "/", "127.0.0.1:7391")).await;
            assert_eq!(home.status, StatusCode::OK);
            assert_eq!(
                home.header_value("content-security-policy"),
                Some(CONTENT_SECURITY_POLICY)
            );
            assert_eq!(home.header_value("x-frame-options"), Some("DENY"));
            assert_eq!(
                home.header_value("cross-origin-opener-policy"),
                Some("same-origin")
            );
            assert_eq!(
                home.header_value("cross-origin-resource-policy"),
                Some("same-origin")
            );
            assert_eq!(home.header_value("referrer-policy"), Some("same-origin"));
            assert_eq!(
                home.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
            assert_eq!(
                home.header_value("content-type"),
                Some("text/html; charset=utf-8")
            );
            let home_text = body_text(home);
            assert!(home_text.contains("<title>t1000</title>"));
            assert!(home_text.contains("t1000 host"));
            assert!(!home_text.contains("TermDeck"));
            assert!(home_text.contains("href=\"/random\""));
            assert!(home_text.contains("Random &amp; Research"));
            assert!(home_text.contains("id=\"termdeck-app\""));
            assert!(home_text.contains("data-termdeck-page=\"home\""));
            assert!(home_text.contains(FRONTEND_CSS_PATH));
            assert!(home_text.contains(FRONTEND_JS_PATH));
            assert!(home_text.contains("Open any window to work with its live terminals."));
            assert!(!home_text.contains("read-only host mirror"));
            assert!(!home_text.contains("<style>"));

            let window = call(&router, request("GET", "/random", "localhost:7391")).await;
            assert_eq!(window.status, StatusCode::OK);
            let window_text = body_text(window);
            assert!(window_text.contains(" · t1000</title>"));
            assert!(!window_text.contains("TermDeck"));
            assert!(window_text.contains("Shell &lt;unsafe&gt;"));
            assert!(window_text.contains("/tmp/&amp;work"));
            assert!(window_text.contains("data-termdeck-page=\"window\""));
            assert!(window_text.contains("data-termdeck-slug=\"random\""));
            assert!(window_text.contains("Pane session-one"));
            assert!(window_text.contains("href=\"/random/t/session-one\""));
            assert!(window_text.contains("Open terminal"));
            assert!(!window_text.contains("Viewer · read-only"));
            assert!(!window_text.contains("<style>"));
        });
    }

    #[test]
    fn static_assets_use_immutable_caching_only_with_matching_content_hash() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let js_href = app_js_asset().href.as_str();
            let hit = call(&router, request("GET", js_href, "127.0.0.1")).await;
            assert_eq!(hit.status, StatusCode::OK);
            assert_eq!(
                hit.header_value("cache-control"),
                Some("public, max-age=31536000, immutable")
            );
            let etag = hit
                .header_value("etag")
                .map(str::to_owned)
                .unwrap_or_default();
            assert!(!etag.is_empty());

            let conditional =
                request("GET", js_href, "127.0.0.1").with_header("if-none-match", etag.as_str());
            let not_modified = call(&router, conditional).await;
            assert_eq!(not_modified.status, StatusCode::NOT_MODIFIED);
            assert_eq!(
                not_modified.header_value("cache-control"),
                Some("public, max-age=31536000, immutable")
            );

            let mismatch = call(
                &router,
                request(
                    "GET",
                    format!("{FRONTEND_JS_PATH}?h=000000000000").as_str(),
                    "127.0.0.1",
                ),
            )
            .await;
            assert_eq!(mismatch.status, StatusCode::OK);
            assert_eq!(
                mismatch.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
        });
    }

    #[test]
    fn static_assets_negotiate_precompressed_brotli_and_gzip_and_preserve_raw_bytes() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let raw = call(&router, request("GET", TERMINAL_JS_PATH, "127.0.0.1")).await;
            assert_eq!(raw.status, StatusCode::OK);
            assert!(raw.header_value("content-encoding").is_none());
            assert_eq!(raw.header_value("vary"), Some("Accept-Encoding"));
            assert_eq!(raw.body.as_ref(), TERMINAL_JS);

            let br = call(
                &router,
                request("GET", TERMINAL_JS_PATH, "127.0.0.1")
                    .with_header("accept-encoding", "gzip, deflate, br"),
            )
            .await;
            assert_eq!(br.status, StatusCode::OK);
            assert_eq!(br.header_value("content-encoding"), Some("br"));
            assert_eq!(br.header_value("vary"), Some("Accept-Encoding"));
            assert!(br.body.len() < TERMINAL_JS.len() / 2);

            let gz = call(
                &router,
                request("GET", TERMINAL_JS_PATH, "127.0.0.1")
                    .with_header("accept-encoding", "gzip"),
            )
            .await;
            assert_eq!(gz.status, StatusCode::OK);
            assert_eq!(gz.header_value("content-encoding"), Some("gzip"));
            assert_eq!(gz.header_value("vary"), Some("Accept-Encoding"));
            assert!(gz.body.len() < TERMINAL_JS.len() / 2);
        });
    }

    #[test]
    fn snapshot_json_negotiates_precompressed_gzip_when_accepted() {
        runtime().block_on(async {
            let window_id = id(WindowId::new("window-big"));
            let route = WindowRoute::restored(window_id.clone(), "big")
                .unwrap_or_else(|error| panic!("invalid test route: {error}"));
            let mut panes = Vec::new();
            for idx in 0..16 {
                let pane_name = format!("session-{idx:02}");
                let pane = PaneSnapshot::new(
                    id(PaneId::new(&pane_name)),
                    Some(id(SessionId::new(&pane_name))),
                    format!("Terminal Tab Number {idx:02} with descriptive title"),
                    format!("/warp/projects/softwares/termdeck/workspace-{idx:02}"),
                    PaneStatus::Running,
                    Some(format!("%{}", idx + 1)),
                    None,
                )
                .unwrap_or_else(|error| panic!("invalid test pane: {error}"));
                panes.push(pane);
            }
            let window = WindowSnapshot::new(window_id, "Big Window", route, panes, None)
                .unwrap_or_else(|error| panic!("invalid test window: {error}"));
            let snap = HostSnapshot::new(
                id(HostId::new("host-test")),
                id(OwnerId::new("owner-test")),
                99,
                unix_ms(),
                vec![window],
            )
            .unwrap_or_else(|error| panic!("invalid test snapshot: {error}"));
            let cache = SnapshotCache::new(Duration::from_secs(30))
                .unwrap_or_else(|error| panic!("cache: {error}"));
            let rendered =
                RenderedSnapshot::new(snap, None).unwrap_or_else(|error| panic!("render: {error}"));
            assert!(rendered.full_json.len() >= super::MIN_COMPRESS_JSON_BYTES);
            assert!(rendered.full_json_gzip.is_some());
            cache
                .publish(rendered)
                .unwrap_or_else(|error| panic!("publish: {error}"));
            let app_state = AppState {
                cache,
                request_slots: Arc::new(Semaphore::new(64)),
                password_slots: Arc::new(Semaphore::new(MAX_PASSWORD_OPERATIONS)),
                auth: None,
                terminal: None,
                tab_actions: None,
                refresh: None,
                activity: RefreshActivity::default(),
                runtime: None,
            };
            let router = build_router(app_state);
            let raw = call(
                &router,
                request("GET", "/_termdeck/api/v1/snapshot", "127.0.0.1"),
            )
            .await;
            assert_eq!(raw.status, StatusCode::OK);
            assert!(raw.header_value("content-encoding").is_none());
            assert_eq!(raw.header_value("vary"), Some("Accept-Encoding"));

            let gz = call(
                &router,
                request("GET", "/_termdeck/api/v1/snapshot", "127.0.0.1")
                    .with_header("accept-encoding", "gzip, br"),
            )
            .await;
            assert_eq!(gz.status, StatusCode::OK);
            assert_eq!(gz.header_value("content-encoding"), Some("gzip"));
            assert_eq!(gz.header_value("vary"), Some("Accept-Encoding"));
            assert!(gz.body.len() < raw.body.len());
        });
    }

    #[test]
    fn permessage_deflate_negotiation_accepts_chrome_offer_and_degrades_incompatible_offers() {
        let mut chrome = HeaderMap::new();
        chrome.insert(
            "sec-websocket-extensions",
            "permessage-deflate; client_max_window_bits",
        );
        assert!(supports_permessage_deflate(&chrome));

        let mut no_ctx = HeaderMap::new();
        no_ctx.insert(
            "sec-websocket-extensions",
            "permessage-deflate; server_no_context_takeover; client_no_context_takeover",
        );
        assert!(supports_permessage_deflate(&no_ctx));

        let mut incompatible = HeaderMap::new();
        incompatible.insert(
            "sec-websocket-extensions",
            "permessage-deflate; server_max_window_bits=12",
        );
        assert!(!supports_permessage_deflate(&incompatible));

        let empty = HeaderMap::new();
        assert!(!supports_permessage_deflate(&empty));

        // Loopback and private LAN sockets skip deflate CPU; Cloudflare /t1000 and WAN enable it.
        assert!(!should_enable_websocket_deflate(&chrome));
        let mut lan = chrome.clone();
        lan.insert("x-forwarded-for", "192.168.68.42");
        assert!(!should_enable_websocket_deflate(&lan));
        let mut cloudflare = chrome.clone();
        cloudflare.insert("x-forwarded-prefix", "/t1000");
        assert!(should_enable_websocket_deflate(&cloudflare));
        let mut wan = chrome;
        wan.insert("x-forwarded-for", "198.51.100.7");
        assert!(should_enable_websocket_deflate(&wan));
        let mut bad_cf = incompatible;
        bad_cf.insert("x-forwarded-prefix", "/t1000");
        assert!(!should_enable_websocket_deflate(&bad_cf));
    }

    #[test]
    fn trusted_forwarded_prefix_is_exact_and_rewrites_all_browser_paths() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let home = call(&router, prefixed_request("GET", "/")).await;
            assert_eq!(home.status, StatusCode::OK);
            assert_eq!(
                home.header_value("x-termdeck-base-path"),
                Some(EXTERNAL_BASE_PATH)
            );
            let home_text = body_text(home);
            assert!(home_text.contains(r#"data-termdeck-base="/t1000""#));
            assert!(home_text.contains(r#"href="/t1000/_termdeck/assets/v9/app.css?h="#));
            assert!(home_text.contains(r#"src="/t1000/_termdeck/assets/v9/app.js?h="#));
            assert!(home_text.contains(r#"href="/t1000/random""#));
            assert!(!home_text.contains("__TERMDECK_BASE_PATH__"));
            assert!(!home_text.contains(r#"href="/_termdeck/"#));

            let window = call(&router, prefixed_request("GET", "/random")).await;
            assert_eq!(window.status, StatusCode::OK);
            let window_text = body_text(window);
            assert!(window_text.contains(r#"data-termdeck-base="/t1000""#));
            assert!(window_text.contains(r#"href="/t1000/random/t/session-one""#));
            assert!(window_text.contains(r#"href="/t1000/_termdeck/assets/v9/app.css?h="#));

            let asset = call(&router, prefixed_request("GET", FRONTEND_CSS_PATH)).await;
            assert_eq!(asset.status, StatusCode::OK);
            assert_eq!(body_text(asset).as_bytes(), APP_CSS);

            let untrusted_host =
                prefixed_request("GET", "/").with_header(FORWARDED_HOST_HEADER, "evil.example");
            let untrusted_host = call(&router, untrusted_host).await;
            assert_eq!(untrusted_host.status, StatusCode::FORBIDDEN);

            let untrusted_proto =
                prefixed_request("GET", "/").with_header(FORWARDED_PROTO_HEADER, "http");
            let untrusted_proto = call(&router, untrusted_proto).await;
            assert_eq!(untrusted_proto.status, StatusCode::FORBIDDEN);

            let mut duplicate = prefixed_request("GET", "/");
            let mut headers = HeaderMap::from_web_request(&duplicate);
            headers.append(FORWARDED_PREFIX_HEADER, EXTERNAL_BASE_PATH);
            duplicate.extensions.insert_typed(headers);
            let duplicate = call(&router, duplicate).await;
            assert_eq!(duplicate.status, StatusCode::BAD_REQUEST);
        });
    }

    #[test]
    fn frontend_assets_are_bounded_api_driven_and_sink_safe() {
        runtime().block_on(async {
            assert!(APP_CSS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(APP_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(TERMINAL_SESSION_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(WORKSPACE_UI_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(WINDOW_HOME_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(CODEX_PALETTE_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(TERMINAL_COPY_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(CLIENT_FILES_JS.len() <= MAX_FRONTEND_ASSET_BYTES);
            assert!(CONTENT_SECURITY_POLICY.contains("script-src 'self'"));
            assert!(CONTENT_SECURITY_POLICY.contains("style-src 'self' 'unsafe-inline'"));
            assert!(CONTENT_SECURITY_POLICY.contains("connect-src 'self'"));
            assert!(!CONTENT_SECURITY_POLICY.contains("script-src 'self' 'unsafe-inline'"));
            assert!(!CONTENT_SECURITY_POLICY.contains("unsafe-eval"));

            let router = build_router(state(30_000, unix_ms()));
            let css = call(&router, request("GET", FRONTEND_CSS_PATH, "127.0.0.1")).await;
            assert_eq!(css.status, StatusCode::OK);
            assert_eq!(
                css.header_value("content-type"),
                Some("text/css; charset=utf-8")
            );
            assert_eq!(
                css.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
            let css_text = body_text(css);
            assert_eq!(css_text.as_bytes(), APP_CSS);

            let javascript =
                call(&router, request("GET", FRONTEND_JS_PATH, "localhost:7391")).await;
            assert_eq!(javascript.status, StatusCode::OK);
            assert_eq!(
                javascript.header_value("content-type"),
                Some("text/javascript; charset=utf-8")
            );
            let script = body_text(javascript);
            assert_eq!(script.as_bytes(), APP_JS);
            let files = call(&router, request("GET", CLIENT_FILES_PATH, "localhost:7391")).await;
            assert_eq!(files.status, StatusCode::OK);
            assert_eq!(
                files.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
            let files = body_text(files);
            assert_eq!(files.as_bytes(), CLIENT_FILES_JS);
            assert!(!files.contains("innerHTML"));
            assert!(!files.contains("eval("));
            let palette = call(
                &router,
                request("GET", CODEX_PALETTE_PATH, "localhost:7391"),
            )
            .await;
            assert_eq!(palette.status, StatusCode::OK);
            let palette = body_text(palette);
            assert_eq!(palette.as_bytes(), CODEX_PALETTE_JS);
            assert!(!palette.contains("innerHTML"));
            assert!(!palette.contains("eval("));
            let copy = call(
                &router,
                request("GET", TERMINAL_COPY_PATH, "localhost:7391"),
            )
            .await;
            assert_eq!(copy.status, StatusCode::OK);
            let copy = body_text(copy);
            assert_eq!(copy.as_bytes(), TERMINAL_COPY_JS);
            assert!(!copy.contains("innerHTML"));
            let scroll = call(
                &router,
                request("GET", TERMINAL_SCROLL_PATH, "localhost:7391"),
            )
            .await;
            assert_eq!(scroll.status, StatusCode::OK);
            let scroll = body_text(scroll);
            assert_eq!(scroll.as_bytes(), TERMINAL_SCROLL_JS);

            let session = call(
                &router,
                request("GET", TERMINAL_SESSION_PATH, "localhost:7391"),
            )
            .await;
            assert_eq!(session.status, StatusCode::OK);
            let session = body_text(session);
            assert_eq!(session.as_bytes(), TERMINAL_SESSION_JS);
            assert!(!session.contains("innerHTML"));
            assert!(!scroll.contains("innerHTML"));
            assert!(!scroll.contains("eval("));
            let window_home =
                call(&router, request("GET", WINDOW_HOME_PATH, "localhost:7391")).await;
            assert_eq!(window_home.status, StatusCode::OK);
            let window_home = body_text(window_home);
            assert_eq!(window_home.as_bytes(), WINDOW_HOME_JS);
            assert!(!window_home.contains("innerHTML"));
            assert!(!window_home.contains("eval("));
            let workspace =
                call(&router, request("GET", WORKSPACE_UI_PATH, "localhost:7391")).await;
            assert_eq!(workspace.status, StatusCode::OK);
            assert_eq!(
                workspace.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
            let workspace = body_text(workspace);
            assert_eq!(workspace.as_bytes(), WORKSPACE_UI_JS);
            assert!(!workspace.contains("innerHTML"));
            assert!(!workspace.contains("eval("));
            assert!(script.contains("/_termdeck/api/v1/snapshot"));
            assert!(script.contains("/_termdeck/api/v1/windows/"));
            assert!(script.contains("textContent"));
            assert!(script.contains("replaceChildren"));
            assert!(script.contains("workspace-action-dialog"));
            assert!(script.contains("workspace-action-notice"));
            assert!(script.contains("workspace-statusbar"));
            assert!(!script.contains("window.confirm("));
            assert!(!script.contains("window.prompt("));
            assert!(session.contains("termdeck.terminal-control.v1"));
            assert!(session.contains("/_termdeck/ws/v1/windows/"));
            assert!(session.contains("new WebSocket"));
            assert!(session.contains("termdeck.terminal.v1"));
            assert!(script.contains("terminal-xterm"));
            assert!(script.contains("AbortController"));
            assert!(script.contains("revision_text"));
            assert!(!script.contains("/control/release"));
            assert!(!script.contains("/input/text"));
            assert!(!script.contains("/input/key"));
            assert!(!script.contains("Take control"));
            assert!(!script.contains("Release control"));
            assert!(!script.contains("Controller active"));
            assert!(!script.contains("typing switches control"));
            assert!(script.contains("Pane ${paneId} · connecting"));
            assert!(script.contains("workspace-headerbar"));
            assert!(script.contains("workspace-tab-close"));
            assert!(script.contains("Hide (keep running)"));
            assert!(script.contains("Kill process…"));
            assert!(!script.contains("workspace-terminal-header"));
            assert!(!script.contains("Reconnecting in"));
            assert!(!script.contains("terminal-composer"));
            for forbidden in [
                "innerHTML",
                "outerHTML",
                "insertAdjacentHTML",
                "document.write",
                "eval(",
                "new Function",
                "localStorage",
                "sessionStorage",
            ] {
                assert!(
                    !script.contains(forbidden),
                    "forbidden frontend sink: {forbidden}"
                );
            }
        });
    }

    #[test]
    fn window_page_bootstraps_the_initial_terminal_before_api_refresh() {
        let rendered = match RenderedSnapshot::new(test_snapshot(unix_ms()), None) {
            Ok(value) => value,
            Err(error) => panic!("could not render initial-pane snapshot: {error}"),
        };
        let window = match rendered.windows.get("random") {
            Some(value) => value,
            None => panic!("rendered random window was missing"),
        };
        let html = match std::str::from_utf8(window.html.as_ref()) {
            Ok(value) => value,
            Err(error) => panic!("window HTML was not UTF-8: {error}"),
        };
        assert!(html.contains("data-termdeck-page=\"window\""));
        assert!(html.contains("data-termdeck-slug=\"random\""));
        assert!(html.contains("data-termdeck-pane=\"session-one\""));
        assert!(html.contains(TERMINAL_JS_PATH));
        assert!(html.contains(FRONTEND_JS_PATH));
        assert!(!html.contains(WINDOW_HOME_PATH));
        assert!(
            std::str::from_utf8(rendered.homepage_html.as_ref())
                .is_ok_and(|home| home.contains(WINDOW_HOME_PATH))
        );
    }

    #[test]
    fn revision_text_preserves_full_u64_for_javascript_clients() {
        let rendered =
            match RenderedSnapshot::new(test_snapshot_with_revision(unix_ms(), u64::MAX), None) {
                Ok(value) => value,
                Err(error) => panic!("could not render maximum revision: {error}"),
            };
        let host = match std::str::from_utf8(rendered.full_json.as_ref()) {
            Ok(value) => value,
            Err(error) => panic!("host JSON was not UTF-8: {error}"),
        };
        assert!(host.contains("\"revision\":18446744073709551615"));
        assert!(host.contains("\"revision_text\":\"18446744073709551615\""));
        let window = match rendered.windows.get("random") {
            Some(value) => value,
            None => panic!("missing rendered window"),
        };
        let window_json = match std::str::from_utf8(window.json.as_ref()) {
            Ok(value) => value,
            Err(error) => panic!("window JSON was not UTF-8: {error}"),
        };
        assert!(window_json.contains("\"revision\":18446744073709551615"));
        assert!(window_json.contains("\"revision_text\":\"18446744073709551615\""));
    }

    #[test]
    fn versioned_json_and_not_found_contracts_are_deterministic() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let snapshot = call(
                &router,
                request("GET", "/_termdeck/api/v1/snapshot", "127.0.0.1"),
            )
            .await;
            assert_eq!(snapshot.status, StatusCode::OK);
            let text = body_text(snapshot);
            assert!(text.contains("\"schema\":\"termdeck.host-snapshot.v1\""));
            assert!(text.contains("\"revision_text\":\"42\""));
            assert!(text.contains("\"path\":\"/random\""));
            for forbidden in [
                "\"command\"",
                "\"last_pid\"",
                "\"recovery_command\"",
                "\"recovery_cwd\"",
                "\"auth_scope_id\"",
                "\"codex_home\"",
                "\"selected_account\"",
                "\"pending_account\"",
                "\"recovery_recipe\"",
                "\"lease_id\"",
            ] {
                assert!(
                    !text.contains(forbidden),
                    "sensitive API field: {forbidden}"
                );
            }

            let missing = call(&router, request("GET", "/missing", "127.0.0.1")).await;
            assert_eq!(missing.status, StatusCode::NOT_FOUND);

            let internal = call(
                &router,
                request("GET", "/_termdeck/not-a-route", "127.0.0.1"),
            )
            .await;
            assert_eq!(internal.status, StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn host_origin_and_method_guards_fail_closed() {
        runtime().block_on(async {
            let router = build_router(state(30_000, unix_ms()));
            let foreign_host = call(&router, request("GET", "/", "termdeck.example")).await;
            assert_eq!(foreign_host.status, MISDIRECTED_REQUEST);

            let foreign_origin =
                request("GET", "/", "127.0.0.1").with_header("origin", "https://evil.example");
            let foreign_origin = call(&router, foreign_origin).await;
            assert_eq!(foreign_origin.status, MISDIRECTED_REQUEST);

            let mutation = call(&router, request("POST", "/", "127.0.0.1")).await;
            assert_eq!(mutation.status, StatusCode::METHOD_NOT_ALLOWED);
        });
    }

    #[test]
    fn expired_stale_snapshot_is_not_served() {
        runtime().block_on(async {
            let now = unix_ms();
            let app_state = state(10, now.saturating_sub(100));
            let failed_at = now.saturating_sub(100);
            if let Err(error) = app_state
                .cache
                .record_error(String::from("source missing"), failed_at)
            {
                panic!("could not mark stale cache: {error}");
            }
            assert_eq!(app_state.cache.last_error_time(), Some(failed_at));
            assert!(matches!(
                app_state.cache.availability(now),
                CacheAvailability::Expired
            ));
            let router = build_router(app_state);
            let response = call(&router, request("GET", "/", "127.0.0.1")).await;
            assert_eq!(response.status, StatusCode::SERVICE_UNAVAILABLE);
        });
    }

    #[test]
    fn repeated_failures_do_not_extend_the_stale_deadline() {
        let cache = match SnapshotCache::new(Duration::from_millis(10)) {
            Ok(value) => value,
            Err(error) => panic!("could not create cache: {error}"),
        };
        let rendered = match RenderedSnapshot::new(test_snapshot(90), None) {
            Ok(value) => value,
            Err(error) => panic!("could not render snapshot: {error}"),
        };
        if let Err(error) = cache.publish(rendered) {
            panic!("could not publish snapshot: {error}");
        }
        let first = match cache.record_error(String::from("first"), 100) {
            Ok(value) => value,
            Err(error) => panic!("could not record first failure: {error}"),
        };
        let repeated = match cache.record_error(String::from("second"), 109) {
            Ok(value) => value,
            Err(error) => panic!("could not record repeated failure: {error}"),
        };
        assert!(first);
        assert!(!repeated);
        assert_eq!(cache.last_error_time(), Some(100));
        assert!(matches!(
            cache.availability(111),
            CacheAvailability::Expired
        ));
    }

    #[test]
    fn many_viewers_do_not_create_control_state_or_unbounded_handlers() {
        let rt = runtime();
        let handle = rt.handle();
        rt.block_on(async {
            let router = Arc::new(build_router(state(30_000, unix_ms())));
            let mut tasks = Vec::with_capacity(64);
            for _index in 0..64 {
                let clone = Arc::clone(&router);
                tasks.push(handle.spawn(async move {
                    call(&clone, request("GET", "/random", "127.0.0.1")).await
                }));
            }
            let mut completed = 0usize;
            for task in tasks {
                let response = task.await;
                assert_eq!(response.status, StatusCode::OK);
                completed = completed.saturating_add(1);
            }
            assert_eq!(completed, 64);
        });
    }

    #[test]
    fn configuration_refuses_unauthenticated_lan_binding() {
        let result = ServerConfig::parse_with_home(
            [OsString::from("--listen"), OsString::from("0.0.0.0:7391")],
            PathBuf::from("/tmp/test-home"),
        );
        assert!(matches!(
            result,
            Err(ServerError::NonLoopbackRequiresAuthentication(_))
        ));
        let help = ServerConfig::parse_with_home(
            [OsString::from("--help")],
            PathBuf::from("/tmp/test-home"),
        );
        assert!(matches!(help, Ok(ConfigAction::Help)));
    }

    #[test]
    fn snapshot_and_window_json_support_etag_304_and_idle_backoff() {
        runtime().block_on(async {
            let state = state(30_000, unix_ms());
            let router = build_router(state.clone());
            for path in [
                "/_termdeck/api/v1/snapshot",
                "/_termdeck/api/v1/windows/random",
            ] {
                let first = call(&router, request("GET", path, "127.0.0.1")).await;
                assert_eq!(first.status, StatusCode::OK);
                let etag = first
                    .header_value("etag")
                    .map(str::to_owned)
                    .unwrap_or_default();
                assert!(!etag.is_empty());

                let conditional =
                    request("GET", path, "127.0.0.1").with_header("if-none-match", etag.as_str());
                let cached = call(&router, conditional).await;
                assert_eq!(cached.status, StatusCode::NOT_MODIFIED);
                assert_eq!(
                    cached.header_value("cache-control"),
                    Some("no-store, max-age=0")
                );
            }

            let base = Duration::from_millis(750);
            let now = unix_ms();
            state.activity.touch(now);
            assert_eq!(state.activity.interval_for(now + 100, base), base);
            assert_eq!(
                state
                    .activity
                    .interval_for(now + super::REFRESH_ACTIVE_WINDOW_MS + 1, base),
                super::REFRESH_IDLE_INTERVAL
            );
            let _guard = state.activity.enter_stream();
            assert_eq!(
                state
                    .activity
                    .interval_for(now + super::REFRESH_ACTIVE_WINDOW_MS + 10_000, base),
                base
            );
        });
    }
}

#[cfg(test)]
mod auth_integration_tests {
    use super::auth_http::{CSRF_HEADER_NAME, HeaderMap};
    use super::{
        APP_CSS, AppState, ConfigAction, EXTERNAL_BASE_PATH, FORWARDED_HOST_HEADER,
        FORWARDED_PREFIX_HEADER, FORWARDED_PROTO_HEADER, HttpAuth, LOGIN_PATH, LOGOUT_PATH,
        MAX_PASSWORD_OPERATIONS, MISDIRECTED_REQUEST, PAIRING_PATH, RefreshActivity,
        RenderedSnapshot, SESSION_PATH, SETUP_PATH, ServerConfig, ServerError, SnapshotCache,
        TERMINAL_JS_PATH, advance_auth_time_fence, build_router, ensure_auth_directory,
        loopback_authority, parse_pairing_form, unix_ms,
    };
    use asupersync::bytes::Bytes;
    use asupersync::runtime::{Runtime, RuntimeBuilder};
    use asupersync::sync::{OwnedSemaphorePermit, Semaphore};
    use asupersync::time::{sleep, timeout, wall_now};
    use asupersync::web::extract::Request;
    use asupersync::web::{Response, Router, StatusCode};
    use std::ffi::OsString;
    use std::fs::{self, DirBuilder};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use termdeck_web_auth::{
        AUTH_DATABASE_FILENAME, AuthLimits, AuthStore, OWNER_PASSWORD_FILENAME,
    };
    use termdeck_web_core::{
        HostId, HostSnapshot, OwnerId, PaneId, PaneSnapshot, PaneStatus, SessionId, WindowId,
        WindowRoute, WindowSnapshot,
    };
    use zeroize::Zeroizing;

    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    const TEST_HOST: &str = "127.0.0.1:7391";
    const TEST_AUTH_TTL_MS: u64 = 15 * 60_000;
    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "termdeck-server-auth-{label}-{}-{sequence}",
                std::process::id()
            ));
            let mut builder = DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            if let Err(error) = builder.create(&path) {
                panic!("could not create HTTP auth test directory: {error}");
            }
            Self(path)
        }

        fn path(&self) -> &Path {
            self.0.as_path()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _result = fs::remove_dir_all(&self.0);
        }
    }

    struct AuthFixture {
        _directory: TestDirectory,
        state: AppState,
        invitations: Vec<Zeroizing<String>>,
    }

    #[derive(Clone)]
    struct CookieJar {
        header: String,
        csrf: String,
    }

    fn runtime() -> Runtime {
        match RuntimeBuilder::current_thread().build() {
            Ok(value) => value,
            Err(error) => panic!("could not create HTTP auth test runtime: {error}"),
        }
    }

    fn id<T>(result: Result<T, termdeck_web_core::IdError>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("invalid HTTP auth test identifier: {error}"),
        }
    }

    fn snapshot(generated_at_unix_ms: u64) -> HostSnapshot {
        let window_id = id(WindowId::new("window-random"));
        let route = WindowRoute::restored(window_id.clone(), "random")
            .unwrap_or_else(|error| panic!("invalid HTTP auth test route: {error}"));
        let pane = PaneSnapshot::new(
            id(PaneId::new("pane-one")),
            Some(id(SessionId::new("session-one"))),
            "Shell",
            "/tmp",
            PaneStatus::Running,
            Some(String::from("%1")),
            None,
        )
        .unwrap_or_else(|error| panic!("invalid HTTP auth test pane: {error}"));
        let window = WindowSnapshot::new(window_id, "Random", route, vec![pane], None)
            .unwrap_or_else(|error| panic!("invalid HTTP auth test window: {error}"));
        HostSnapshot::new(
            id(HostId::new("host-test")),
            id(OwnerId::new("owner-test")),
            1,
            generated_at_unix_ms,
            vec![window],
        )
        .unwrap_or_else(|error| panic!("invalid HTTP auth test snapshot: {error}"))
    }

    fn fixture(labels: &[&str]) -> AuthFixture {
        let directory = TestDirectory::new("fixture");
        let now_ms = unix_ms();
        let store = AuthStore::open_or_create(
            directory.path(),
            id(HostId::new("host-test")),
            id(OwnerId::new("owner-test")),
            now_ms,
            AuthLimits::default(),
        )
        .unwrap_or_else(|error| panic!("could not open HTTP auth fixture store: {error}"));
        let mut invitations = Vec::new();
        for label in labels {
            let invitation = store
                .create_invitation(label, now_ms, TEST_AUTH_TTL_MS)
                .unwrap_or_else(|error| panic!("could not create HTTP auth invitation: {error}"));
            invitations.push(Zeroizing::new(
                invitation.secret().expose_secret().to_owned(),
            ));
        }
        let auth = HttpAuth::new(store, TEST_AUTH_TTL_MS, false)
            .unwrap_or_else(|error| panic!("could not create HTTP auth fixture: {error}"));
        let cache = SnapshotCache::new(Duration::from_millis(30_000))
            .unwrap_or_else(|error| panic!("could not create HTTP auth cache: {error}"));
        let rendered = RenderedSnapshot::new(snapshot(now_ms), None)
            .unwrap_or_else(|error| panic!("could not render HTTP auth snapshot: {error}"));
        cache
            .publish(rendered)
            .unwrap_or_else(|error| panic!("could not publish HTTP auth snapshot: {error}"));
        AuthFixture {
            _directory: directory,
            state: AppState {
                cache,
                refresh: None,
                activity: RefreshActivity::default(),
                request_slots: Arc::new(Semaphore::new(64)),
                password_slots: Arc::new(Semaphore::new(MAX_PASSWORD_OPERATIONS)),
                auth: Some(Arc::new(auth)),
                terminal: None,
                tab_actions: None,
                runtime: None,
            },
            invitations,
        }
    }

    fn request(method: &str, uri: &str, body: impl Into<Bytes>) -> Request {
        let (path, query) = match uri.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (uri, None),
        };
        let mut req = Request::new(method, path)
            .with_header("host", TEST_HOST)
            .with_body(body.into());
        if let Some(q) = query {
            req = req.with_query(q);
        }
        req
    }

    fn with_external_prefix(req: Request) -> Request {
        req.with_header(FORWARDED_PREFIX_HEADER, EXTERNAL_BASE_PATH)
            .with_header(FORWARDED_PROTO_HEADER, "https")
            .with_header(FORWARDED_HOST_HEADER, "maxchat.semiotech.org")
    }

    fn authenticated_get(uri: &str, cookies: &CookieJar) -> Request {
        request("GET", uri, Bytes::new()).with_header("cookie", cookies.header.as_str())
    }

    fn unsafe_request(
        method: &str,
        uri: &str,
        body: impl Into<Bytes>,
        cookies: Option<&CookieJar>,
        csrf: bool,
    ) -> Request {
        let mut req = request(method, uri, body)
            .with_header("origin", "http://127.0.0.1:7391")
            .with_header("sec-fetch-site", "same-origin")
            .with_header("sec-fetch-mode", "cors");
        if let Some(cookies) = cookies {
            req = req.with_header("cookie", cookies.header.as_str());
            if csrf {
                req = req.with_header(CSRF_HEADER_NAME, cookies.csrf.as_str());
            }
        }
        req
    }

    // Keep the double-submit cookie/header pair valid while changing only
    // whether the login exists or owns that CSRF capability.
    fn csrf_cookies(session: Option<&CookieJar>, csrf: &CookieJar) -> CookieJar {
        let csrf_value = csrf.csrf.as_str();
        let mut cookie = format!("termdeck_csrf={csrf_value}");
        if let Some(session) = session {
            let session_pair = session
                .header
                .split("; ")
                .find(|pair| pair.starts_with("termdeck_session="))
                .unwrap_or_else(|| panic!("fixture session cookie missing"));
            cookie = format!("{session_pair}; {cookie}");
        }
        CookieJar {
            header: cookie,
            csrf: csrf.csrf.clone(),
        }
    }

    fn json_post(
        uri: &str,
        body: &serde_json::Value,
        cookies: &CookieJar,
        machine_key: Option<&str>,
    ) -> Request {
        let mut req = unsafe_request("POST", uri, body.to_string(), Some(cookies), true)
            .with_header("content-type", "application/json");
        if let Some(key) = machine_key {
            req = req.with_header(super::machine_http::MACHINE_HEADER, key);
        }
        req
    }

    async fn call(router: &Router, request: Request) -> Response {
        let cx = super::current_cx();
        router.handle_with_cx(&cx, request).await
    }

    fn expect_json(response: Response, status: StatusCode) -> serde_json::Value {
        assert_eq!(response.status, status);
        serde_json::from_str(&body_text(response))
            .unwrap_or_else(|error| panic!("invalid HTTP fixture JSON: {error}"))
    }

    fn assert_error(response: Response, status: StatusCode, message: &str) {
        if status == StatusCode::UNAUTHORIZED {
            assert_eq!(
                response.header_value("www-authenticate"),
                Some("TermDeckSession"),
            );
        }
        let value = expect_json(response, status);
        assert_eq!(value["error"], message);
    }

    /// Expires the fixture sessions by advancing the persisted time fence.
    ///
    /// `now_ms` only reads the fence now, so the expiry needs the explicit
    /// write the background task uses.
    fn expire_sessions(fixture: &AuthFixture) {
        fixture
            .state
            .auth
            .as_ref()
            .unwrap_or_else(|| panic!("fixture authentication missing"))
            .advance_time_fence(unix_ms() + TEST_AUTH_TTL_MS + 1)
            .unwrap_or_else(|error| panic!("could not expire fixture sessions: {error}"));
    }

    async fn fresh_login(fixture: &AuthFixture, router: &Router) -> CookieJar {
        let auth = fixture
            .state
            .auth
            .as_ref()
            .unwrap_or_else(|| panic!("fixture authentication missing"));
        let invitation = auth
            .machine_stores()
            .0
            .create_invitation("Fresh fixture login", unix_ms(), TEST_AUTH_TTL_MS)
            .unwrap_or_else(|error| panic!("could not create fresh fixture invitation: {error}"));
        pair(router, invitation.secret().expose_secret()).await
    }

    fn pairing_request(secret: &str) -> Request {
        let body = format!("invitation={secret}");
        unsafe_request("POST", PAIRING_PATH, body, None, false)
            .with_header("content-type", "application/x-www-form-urlencoded")
    }

    fn password_request(
        path: &str,
        password: &str,
        confirmation: Option<&str>,
        label: &str,
    ) -> Request {
        let mut body = format!("password={password}&label={label}");
        if let Some(confirmation) = confirmation {
            body.push_str("&confirm=");
            body.push_str(confirmation);
        }
        password_form_request(path, body)
    }

    fn password_form_request(path: &str, body: String) -> Request {
        unsafe_request("POST", path, body, None, false)
            .with_header("content-type", "application/x-www-form-urlencoded")
    }

    fn cookies_from_response(response: &Response) -> CookieJar {
        let mut session_pair: Option<String> = None;
        let mut csrf_pair: Option<String> = None;
        for text in &response.set_cookies {
            let pair = text
                .split(';')
                .next()
                .unwrap_or_else(|| panic!("missing HTTP auth cookie pair"));
            if pair.starts_with("termdeck_session=") {
                assert!(text.contains("HttpOnly"));
                assert!(text.contains("SameSite=Strict"));
                assert!(!text.contains("Domain="));
                session_pair = Some(pair.to_owned());
            } else if pair.starts_with("termdeck_csrf=") {
                assert!(!text.contains("HttpOnly"));
                assert!(text.contains("SameSite=Strict"));
                assert!(!text.contains("Domain="));
                csrf_pair = Some(pair.to_owned());
            }
        }
        let session_pair = session_pair.unwrap_or_else(|| panic!("missing session cookie"));
        let csrf_pair = csrf_pair.unwrap_or_else(|| panic!("missing CSRF cookie"));
        let csrf_value = csrf_pair
            .split_once('=')
            .map(|(_name, value)| value)
            .unwrap_or_else(|| panic!("invalid CSRF cookie pair"));
        CookieJar {
            header: format!("{session_pair}; {csrf_pair}"),
            csrf: csrf_value.to_owned(),
        }
    }

    fn body_text(response: Response) -> String {
        String::from_utf8(response.body.to_vec())
            .unwrap_or_else(|error| panic!("HTTP auth response was not UTF-8: {error}"))
    }

    async fn pair(router: &Router, secret: &str) -> CookieJar {
        let response = call(router, pairing_request(secret)).await;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        assert_eq!(response.header_value("location"), Some("/"));
        cookies_from_response(&response)
    }

    #[test]
    fn disabled_auth_mode_preserves_read_only_routes_and_hides_auth_endpoints() {
        runtime().block_on(async {
            let cache = SnapshotCache::new(Duration::from_millis(30_000))
                .unwrap_or_else(|error| panic!("could not create disabled auth cache: {error}"));
            cache
                .publish(
                    RenderedSnapshot::new(snapshot(unix_ms()), None).unwrap_or_else(|error| {
                        panic!("could not render disabled auth state: {error}")
                    }),
                )
                .unwrap_or_else(|error| panic!("could not publish disabled auth state: {error}"));
            let router = build_router(AppState {
                cache,
                request_slots: Arc::new(Semaphore::new(64)),
                password_slots: Arc::new(Semaphore::new(MAX_PASSWORD_OPERATIONS)),
                auth: None,
                terminal: None,
                tab_actions: None,
                refresh: None,
                activity: RefreshActivity::default(),
                runtime: None,
            });
            let home = call(&router, request("GET", "/", Bytes::new())).await;
            assert_eq!(home.status, StatusCode::OK);
            let pairing = call(&router, request("GET", PAIRING_PATH, Bytes::new())).await;
            assert_eq!(pairing.status, StatusCode::NOT_FOUND);
            let session = call(
                &router,
                request("GET", "/_termdeck/api/v1/session", Bytes::new()),
            )
            .await;
            assert_eq!(session.status, StatusCode::NOT_FOUND);
        });
    }

    #[test]
    fn external_prefix_preserves_password_authentication_and_redirects() {
        runtime().block_on(async {
            let fixture = fixture(&[]);
            let router = build_router(fixture.state.clone());
            let password = "termdeck-test-owner-password-2026";

            let home = call(
                &router,
                with_external_prefix(request("GET", "/", Bytes::new())),
            )
            .await;
            assert_eq!(home.status, StatusCode::SEE_OTHER);
            assert_eq!(
                home.header_value("location"),
                Some("/t1000/_termdeck/login")
            );

            let login = call(
                &router,
                with_external_prefix(request("GET", LOGIN_PATH, Bytes::new())),
            )
            .await;
            assert_eq!(login.status, StatusCode::SEE_OTHER);
            assert_eq!(
                login.header_value("location"),
                Some("/t1000/_termdeck/setup")
            );

            let setup_page = call(
                &router,
                with_external_prefix(request("GET", SETUP_PATH, Bytes::new())),
            )
            .await;
            assert_eq!(setup_page.status, StatusCode::OK);
            let setup_text = body_text(setup_page);
            assert!(setup_text.contains(r#"href="/t1000/_termdeck/assets/v9/app.css?h="#));
            assert!(setup_text.contains(r#"action="/t1000/_termdeck/setup""#));
            assert!(!setup_text.contains("__TERMDECK_BASE_PATH__"));

            let setup = call(
                &router,
                with_external_prefix(password_request(
                    SETUP_PATH,
                    password,
                    Some(password),
                    "External browser",
                )),
            )
            .await;
            assert_eq!(setup.status, StatusCode::SEE_OTHER);
            assert_eq!(setup.header_value("location"), Some("/t1000/"));
            for value in &setup.set_cookies {
                assert!(value.contains("; Path=/t1000;"));
                assert!(!value.contains("; Path=/;"));
            }
            let cookies = cookies_from_response(&setup);

            let authenticated = call(
                &router,
                with_external_prefix(authenticated_get("/_termdeck/api/v1/snapshot", &cookies)),
            )
            .await;
            assert_eq!(authenticated.status, StatusCode::OK);
        });
    }

    #[test]
    fn password_only_setup_and_login_preserve_device_sessions() {
        runtime().block_on(async {
            let fixture = fixture(&[]);
            let router = build_router(fixture.state.clone());
            let password = "correct-password-123";
            let mut sessions = Vec::new();

            for (path, input_count, autocomplete, form) in [
                (
                    SETUP_PATH,
                    2,
                    "new-password",
                    format!("password={password}&confirm={password}"),
                ),
                (
                    LOGIN_PATH,
                    1,
                    "current-password",
                    format!("password={password}"),
                ),
            ] {
                let page = call(&router, request("GET", path, Bytes::new())).await;
                assert_eq!(page.status, StatusCode::OK);
                let html = body_text(page);
                assert_eq!(html.matches("<input ").count(), input_count);
                assert_eq!(html.matches(r#"type="password""#).count(), input_count);
                assert!(html.contains(format!(r#"autocomplete="{autocomplete}""#).as_str()));
                assert!(html.contains(r#"class="auth-page""#));
                assert!(html.contains("required autofocus"));
                assert!(!html.contains(r#"aria-invalid="true""#));
                assert!(!html.contains("Device name"));
                assert!(!html.contains(r#"name="label""#));

                let response = call(&router, password_form_request(path, form)).await;
                assert_eq!(response.status, StatusCode::SEE_OTHER);
                sessions.push(cookies_from_response(&response));
            }

            // An automatic display label must not merge or revoke browser sessions.
            assert_ne!(sessions[0].header, sessions[1].header);
            for cookies in &sessions {
                let session = call(&router, authenticated_get(SESSION_PATH, cookies)).await;
                assert_eq!(session.status, StatusCode::OK);
                assert!(body_text(session).contains(r#""device_label":"Browser""#));
            }

            for (form, status) in [
                (String::new(), StatusCode::BAD_REQUEST),
                (
                    String::from("password=wrong-password"),
                    StatusCode::UNAUTHORIZED,
                ),
            ] {
                let response = call(&router, password_form_request(LOGIN_PATH, form)).await;
                assert_eq!(response.status, status);
                assert!(response.set_cookies.is_empty());
                let html = body_text(response);
                assert_eq!(html.matches("<input ").count(), 1);
                assert!(html.contains(r#"aria-invalid="true" aria-describedby="auth-error""#));
                assert!(html.contains(r#"class="auth-error" role="alert""#));
                assert!(!html.to_ascii_lowercase().contains("device name"));
                assert!(!html.contains(r#"name="label""#));
            }
        });
    }

    #[test]
    fn password_setup_login_logout_and_capacity_are_fail_closed() {
        runtime().block_on(async {
            let fixture = fixture(&[]);
            let router = build_router(fixture.state.clone());
            let password = "correct-password-123";

            let unauthenticated_home = call(&router, request("GET", "/", Bytes::new())).await;
            assert_eq!(unauthenticated_home.status, StatusCode::SEE_OTHER);
            assert_eq!(
                unauthenticated_home.header_value("location"),
                Some(LOGIN_PATH)
            );

            let login_before_setup = call(&router, request("GET", LOGIN_PATH, Bytes::new())).await;
            assert_eq!(login_before_setup.status, StatusCode::SEE_OTHER);
            assert_eq!(
                login_before_setup.header_value("location"),
                Some(SETUP_PATH)
            );

            let setup_page = call(&router, request("GET", SETUP_PATH, Bytes::new())).await;
            assert_eq!(setup_page.status, StatusCode::OK);
            let setup_text = body_text(setup_page);
            assert!(setup_text.contains("Choose your t1000 password"));
            assert!(!setup_text.contains("invitation"));

            let mismatch = call(
                &router,
                password_request(SETUP_PATH, password, Some("different-password"), "Laptop"),
            )
            .await;
            assert_eq!(mismatch.status, StatusCode::BAD_REQUEST);

            let setup = call(
                &router,
                password_request(SETUP_PATH, password, Some(password), "Laptop"),
            )
            .await;
            assert_eq!(setup.status, StatusCode::SEE_OTHER);
            assert_eq!(setup.header_value("location"), Some("/"));
            let first_session = cookies_from_response(&setup);

            let password_path = fixture._directory.path().join(OWNER_PASSWORD_FILENAME);
            let auth_path = fixture._directory.path().join(AUTH_DATABASE_FILENAME);
            let password_bytes = fs::read(&password_path)
                .unwrap_or_else(|error| panic!("could not read owner password record: {error}"));
            let auth_bytes = fs::read(&auth_path)
                .unwrap_or_else(|error| panic!("could not read authentication database: {error}"));
            assert!(
                !password_bytes
                    .windows(password.len())
                    .any(|window| window == password.as_bytes())
            );
            assert!(
                !auth_bytes
                    .windows(password.len())
                    .any(|window| window == password.as_bytes())
            );

            let authenticated_snapshot = call(
                &router,
                authenticated_get("/_termdeck/api/v1/snapshot", &first_session),
            )
            .await;
            assert_eq!(authenticated_snapshot.status, StatusCode::OK);

            let setup_after_configuration =
                call(&router, request("GET", SETUP_PATH, Bytes::new())).await;
            assert_eq!(setup_after_configuration.status, StatusCode::SEE_OTHER);
            assert_eq!(
                setup_after_configuration.header_value("location"),
                Some(LOGIN_PATH)
            );

            let pairing_after_configuration =
                call(&router, request("GET", PAIRING_PATH, Bytes::new())).await;
            assert_eq!(pairing_after_configuration.status, StatusCode::SEE_OTHER);
            assert_eq!(
                pairing_after_configuration.header_value("location"),
                Some(LOGIN_PATH)
            );

            let logout = call(
                &router,
                unsafe_request(
                    "POST",
                    "/_termdeck/api/v1/logout",
                    Bytes::new(),
                    Some(&first_session),
                    true,
                ),
            )
            .await;
            assert_eq!(logout.status, StatusCode::OK);

            let wrong_password = call(
                &router,
                password_request(LOGIN_PATH, "wrong-password", None, "Laptop2"),
            )
            .await;
            assert_eq!(wrong_password.status, StatusCode::UNAUTHORIZED);
            assert!(body_text(wrong_password).contains("The password was not accepted"));

            let held = OwnedSemaphorePermit::try_acquire_arc(&fixture.state.password_slots, 1)
                .unwrap_or_else(|error| panic!("could not hold password semaphore: {error}"));
            let capacity = call(
                &router,
                password_request(LOGIN_PATH, password, None, "Laptop2"),
            )
            .await;
            assert_eq!(capacity.status, StatusCode::SERVICE_UNAVAILABLE);
            drop(held);

            let login = call(
                &router,
                password_request(LOGIN_PATH, password, None, "Laptop2"),
            )
            .await;
            assert_eq!(login.status, StatusCode::SEE_OTHER);
            let second_session = cookies_from_response(&login);
            let session = call(&router, authenticated_get(SESSION_PATH, &second_session)).await;
            assert_eq!(session.status, StatusCode::OK);
            assert!(body_text(session).contains("\"device_label\":\"Laptop2\""));
        });
    }

    /// The persisted authentication fence lives in the auth store, so the
    /// observable effect of an authenticated request is that the auth database
    /// file is not rewritten.
    fn auth_database_bytes(fixture: &AuthFixture) -> Vec<u8> {
        let path = fixture
            .state
            .auth
            .as_ref()
            .unwrap_or_else(|| panic!("fixture authentication missing"))
            .machine_stores()
            .0
            .database_path()
            .to_owned();
        fs::read(&path).unwrap_or_else(|error| panic!("could not read the auth database: {error}"))
    }

    #[test]
    fn an_authenticated_get_does_not_advance_the_stored_authentication_fence() {
        runtime().block_on(async {
            let fixture = fixture(&["Fence"]);
            let router = build_router(fixture.state.clone());
            let owner = pair(&router, fixture.invitations[0].as_str()).await;
            let before = auth_database_bytes(&fixture);
            let response = call(&router, authenticated_get(SESSION_PATH, &owner)).await;
            assert_eq!(response.status, StatusCode::OK);
            let after = auth_database_bytes(&fixture);
            assert_eq!(
                before, after,
                "an authenticated GET must not write the authentication database"
            );
        });
    }

    #[test]
    fn the_auth_gate_answers_on_the_blocking_pool_and_keeps_its_status_codes() {
        runtime().block_on(async {
            let fixture = fixture(&["Gate"]);
            let router = build_router(fixture.state.clone());
            let anonymous = call(&router, request("GET", SESSION_PATH, Bytes::new())).await;
            assert_error(
                anonymous,
                StatusCode::UNAUTHORIZED,
                "authentication-required",
            );
            let owner = pair(&router, fixture.invitations[0].as_str()).await;
            let authenticated = call(&router, authenticated_get(SESSION_PATH, &owner)).await;
            assert_eq!(authenticated.status, StatusCode::OK);
            let rejected = call(
                &router,
                unsafe_request("POST", LOGOUT_PATH, Bytes::new(), Some(&owner), false),
            )
            .await;
            assert_error(rejected, StatusCode::FORBIDDEN, "request-forbidden");
        });
    }

    #[test]
    fn the_background_fence_advance_task_starts_and_stops_cleanly() {
        let rt = runtime();
        let rt_handle = rt.handle();
        rt.block_on(async {
            let fixture = fixture(&["Fence"]);
            let before = auth_database_bytes(&fixture);
            let stop = Arc::new(super::ShutdownFlag::new());
            let handle = rt_handle.spawn(advance_auth_time_fence(
                fixture
                    .state
                    .auth
                    .clone()
                    .unwrap_or_else(|| panic!("fixture authentication missing")),
                Duration::from_millis(20),
                Arc::clone(&stop),
            ));
            let advanced = timeout(wall_now(), Duration::from_secs(5), async {
                while auth_database_bytes(&fixture) == before {
                    sleep(wall_now(), Duration::from_millis(20)).await;
                }
            })
            .await;
            stop.trigger();
            assert!(
                timeout(wall_now(), Duration::from_secs(2), handle)
                    .await
                    .is_ok(),
                "the fence task must stop cleanly when notified"
            );
            assert!(
                advanced.is_ok(),
                "the background task must advance the persisted authentication fence"
            );
        });
    }

    #[test]
    fn pairing_protects_state_and_logout_requires_exact_csrf_metadata() {
        runtime().block_on(async {
            let fixture = fixture(&["Laptop"]);
            let router = build_router(fixture.state.clone());
            let unauthenticated_home = call(&router, request("GET", "/", Bytes::new())).await;
            assert_eq!(unauthenticated_home.status, StatusCode::SEE_OTHER);
            assert_eq!(
                unauthenticated_home.header_value("location"),
                Some(LOGIN_PATH)
            );
            let unauthenticated_api = call(
                &router,
                request("GET", "/_termdeck/api/v1/snapshot", Bytes::new()),
            )
            .await;
            assert_eq!(unauthenticated_api.status, StatusCode::UNAUTHORIZED);
            assert!(unauthenticated_api.has_header("www-authenticate"));
            let asset = call(
                &router,
                request("GET", "/_termdeck/assets/v9/app.css", Bytes::new()),
            )
            .await;
            assert_eq!(asset.status, StatusCode::OK);
            assert_eq!(body_text(asset).as_bytes(), APP_CSS);
            let terminal_asset =
                call(&router, request("GET", TERMINAL_JS_PATH, Bytes::new())).await;
            assert_eq!(terminal_asset.status, StatusCode::OK);
            assert_eq!(
                terminal_asset.header_value("cache-control"),
                Some("no-store, max-age=0")
            );
            let pairing_page = call(&router, request("GET", PAIRING_PATH, Bytes::new())).await;
            assert_eq!(pairing_page.status, StatusCode::SEE_OTHER);
            assert_eq!(pairing_page.header_value("location"), Some(SETUP_PATH));

            let missing_metadata = request(
                "POST",
                PAIRING_PATH,
                format!("invitation={}", fixture.invitations[0].as_str()),
            )
            .with_header("content-type", "application/x-www-form-urlencoded");
            let missing_metadata = call(&router, missing_metadata).await;
            assert_eq!(missing_metadata.status, StatusCode::FORBIDDEN);

            let cookies = pair(&router, fixture.invitations[0].as_str()).await;
            let replay = call(&router, pairing_request(fixture.invitations[0].as_str())).await;
            assert_eq!(replay.status, StatusCode::UNAUTHORIZED);

            let home = call(&router, authenticated_get("/", &cookies)).await;
            assert_eq!(home.status, StatusCode::OK);
            let session = call(
                &router,
                authenticated_get("/_termdeck/api/v1/session", &cookies),
            )
            .await;
            assert_eq!(session.status, StatusCode::OK);
            let session_text = body_text(session);
            assert!(session_text.contains("\"device_label\":\"Laptop\""));
            assert!(!session_text.contains("tds1_"));
            assert!(!session_text.contains("tdc1_"));

            let missing_csrf = call(
                &router,
                unsafe_request(
                    "POST",
                    "/_termdeck/api/v1/logout",
                    Bytes::new(),
                    Some(&cookies),
                    false,
                ),
            )
            .await;
            assert_eq!(missing_csrf.status, StatusCode::FORBIDDEN);

            let wrong_origin = unsafe_request(
                "POST",
                "/_termdeck/api/v1/logout",
                Bytes::new(),
                Some(&cookies),
                true,
            )
            .with_header("origin", "http://localhost:7391");
            let wrong_origin = call(&router, wrong_origin).await;
            assert_eq!(wrong_origin.status, MISDIRECTED_REQUEST);

            let logout = call(
                &router,
                unsafe_request(
                    "POST",
                    "/_termdeck/api/v1/logout",
                    Bytes::new(),
                    Some(&cookies),
                    true,
                ),
            )
            .await;
            assert_eq!(logout.status, StatusCode::OK);
            assert!(
                logout
                    .set_cookies
                    .iter()
                    .all(|text| text.contains("Max-Age=0"))
            );
            let revoked = call(
                &router,
                authenticated_get("/_termdeck/api/v1/session", &cookies),
            )
            .await;
            assert_eq!(revoked.status, StatusCode::UNAUTHORIZED);
        });
    }

    #[test]
    fn machine_routes_require_login_csrf_and_separate_enrollment() {
        runtime().block_on(async {
            use crate::machine_http;
            use termdeck_web_auth::{SecretKind, SecretToken};
            const PATH: &str = "/_termdeck/api/v1/machines";
            const CURRENT: &str = "/_termdeck/api/v1/machines/current";
            let fixture = fixture(&["Browser A", "Browser B"]);
            let router = build_router(fixture.state.clone());
            let a = pair(&router, fixture.invitations[0].as_str()).await;
            let b = pair(&router, fixture.invitations[1].as_str()).await;
            let key = SecretToken::generate(SecretKind::Machine)
                .unwrap_or_else(|e| panic!("randomness: {e}"));
            let new_key = SecretToken::generate(SecretKind::Machine)
                .unwrap_or_else(|e| panic!("randomness: {e}"));
            let body = serde_json::json!({"operation":"enroll","request_id":"a".repeat(32),"credential":key.expose_secret(),"label":"Laptop A"});
            let mutation = |value: &serde_json::Value, cookie: Option<&CookieJar>, csrf: bool| {
                unsafe_request("POST", PATH, value.to_string(), cookie, csrf)
                    .with_header("content-type", "application/json")
            };
            let identify = |cookie: &CookieJar, key: Option<&str>| {
                let mut r = authenticated_get(CURRENT, cookie);
                if let Some(key) = key {
                    r = r.with_header(machine_http::MACHINE_HEADER, key);
                }
                r
            };
            for (cookie, csrf, status) in [
                (None, false, StatusCode::UNAUTHORIZED),
                (Some(&a), false, StatusCode::FORBIDDEN),
            ] {
                let r = call(&router, mutation(&body, cookie, csrf)).await;
                assert_eq!(r.status, status);
            }
            let response = call(&router, mutation(&body, Some(&a), true)).await;
            assert_eq!(response.status, StatusCode::OK);
            let text = body_text(response);
            assert!(!text.contains(key.expose_secret()));
            let value: serde_json::Value =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("JSON: {e}"));
            let machine = value["machine"]["machine_id"].clone();
            let repeated = call(&router, mutation(&body, Some(&a), true)).await;
            assert_eq!(repeated.status, StatusCode::OK);
            assert_eq!(body_text(repeated), text);
            let mut conflict = body.clone();
            conflict["label"] = "changed".into();
            assert_eq!(
                call(&router, mutation(&conflict, Some(&a), true)).await.status,
                StatusCode::CONFLICT
            );
            for cookie in [&a, &b] {
                assert_eq!(
                    call(&router, identify(cookie, None)).await.status,
                    StatusCode::FORBIDDEN
                );
            }
            assert_eq!(
                call(&router, identify(&a, Some(key.expose_secret())))
                    .await
                    .status,
                StatusCode::OK
            );
            let malformed = [
                serde_json::json!({}),
                serde_json::json!({"operation":"enroll","request_id":"../x","label":"X","credential":"bad"}),
                serde_json::json!({"operation":"enroll","request_id":"b".repeat(32),"label":"x".repeat(5000),"credential":key.expose_secret()}),
                serde_json::json!({"operation":"enroll","request_id":"b".repeat(32),"label":"X","credential":key.expose_secret(),"server_path":"/tmp"}),
            ];
            for bad in malformed {
                assert_eq!(
                    call(&router, mutation(&bad, Some(&a), true)).await.status,
                    StatusCode::BAD_REQUEST
                );
            }
            let rename = serde_json::json!({"operation":"rename","request_id":"b".repeat(32),"machine_id":machine,"credential":key.expose_secret(),"label":"Renamed laptop"});
            assert_eq!(
                call(&router, mutation(&rename, Some(&a), true)).await.status,
                StatusCode::OK
            );
            let rotate = serde_json::json!({"operation":"rotate","request_id":"c".repeat(32),"machine_id":machine,"credential":key.expose_secret(),"new_credential":new_key.expose_secret()});
            for _ in 0..2 {
                assert_eq!(
                    call(&router, mutation(&rotate, Some(&a), true)).await.status,
                    StatusCode::OK
                );
            }
            assert_eq!(
                call(&router, identify(&a, Some(key.expose_secret())))
                    .await
                    .status,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                call(&router, identify(&a, Some(new_key.expose_secret())))
                    .await
                    .status,
                StatusCode::OK
            );
            let revoke = serde_json::json!({"operation":"revoke","request_id":"d".repeat(32),"machine_id":machine});
            assert_eq!(
                call(&router, mutation(&revoke, Some(&b), true)).await.status,
                StatusCode::OK
            );
            assert_eq!(
                call(&router, identify(&a, Some(new_key.expose_secret())))
                    .await
                    .status,
                StatusCode::FORBIDDEN
            );
            assert_eq!(
                call(&router, authenticated_get(SESSION_PATH, &a))
                    .await
                    .status,
                StatusCode::OK
            );
            let machines = call(&router, authenticated_get(PATH, &a)).await;
            let listed: serde_json::Value = serde_json::from_str(&body_text(machines))
                .unwrap_or_else(|e| panic!("JSON: {e}"));
            assert_eq!(listed["machines"].as_array().map(Vec::len), Some(1));
            let auth = fixture
                .state
                .auth
                .as_ref()
                .unwrap_or_else(|| panic!("auth missing"));
            auth.advance_time_fence(unix_ms() + TEST_AUTH_TTL_MS + 1)
                .unwrap_or_else(|e| panic!("time: {e}"));
            assert_eq!(
                call(&router, mutation(&body, Some(&a), true)).await.status,
                StatusCode::UNAUTHORIZED
            );
        });
    }

    #[test]
    fn machine_http_denials_are_independent_and_expiry_preserves_enrollment() {
        runtime().block_on(async {
            use super::machine_http;
            use termdeck_web_auth::{SecretKind, SecretToken};

            const MACHINES: &str = "/_termdeck/api/v1/machines";
            const CURRENT: &str = "/_termdeck/api/v1/machines/current";
            let fixture = fixture(&["Owner", "Other login"]);
            let router = build_router(fixture.state.clone());
            let owner = pair(&router, fixture.invitations[0].as_str()).await;
            let other = pair(&router, fixture.invitations[1].as_str()).await;
            let anonymous = csrf_cookies(None, &owner);
            let wrong_binding = csrf_cookies(Some(&owner), &other);
            let key = SecretToken::generate(SecretKind::Machine)
                .unwrap_or_else(|error| panic!("fixture randomness failed: {error}"));
            let enroll = serde_json::json!({
                "operation":"enroll", "request_id":"a".repeat(32),
                "credential":key.expose_secret(), "label":"Independent controls",
            });
            for (cookies, csrf, status, message) in [
                (
                    &anonymous,
                    true,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                ),
                (&owner, false, StatusCode::FORBIDDEN, "request-forbidden"),
                (
                    &wrong_binding,
                    true,
                    StatusCode::FORBIDDEN,
                    "request-forbidden",
                ),
            ] {
                let mut request = json_post(MACHINES, &enroll, cookies, None);
                if !csrf {
                    request.headers.remove(CSRF_HEADER_NAME);
                }
                assert_error(call(&router, request).await, status, message);
            }
            let empty = expect_json(
                call(&router, authenticated_get(MACHINES, &owner)).await,
                StatusCode::OK,
            );
            assert_eq!(empty["machines"], serde_json::json!([]));

            let mut malformed = json_post(MACHINES, &enroll, &owner, None);
            malformed.body = Bytes::from_static(b"{");
            assert_error(
                call(&router, malformed).await,
                StatusCode::BAD_REQUEST,
                "invalid machine request",
            );
            let enrolled = expect_json(
                call(&router, json_post(MACHINES, &enroll, &owner, None)).await,
                StatusCode::OK,
            );
            assert!(!enrolled.to_string().contains(key.expose_secret()));
            let rename = serde_json::json!({
                "operation":"rename", "request_id":"b".repeat(32),
                "machine_id":enrolled["machine"]["machine_id"],
                "credential":key.expose_secret(), "label":"Still enrolled",
            });
            let current = |cookies: &CookieJar| {
                authenticated_get(CURRENT, cookies)
                    .with_header(machine_http::MACHINE_HEADER, key.expose_secret())
            };
            for request in [authenticated_get(MACHINES, &anonymous), current(&anonymous)] {
                assert_error(
                    call(&router, request).await,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                );
            }
            assert_error(
                call(&router, authenticated_get(CURRENT, &owner)).await,
                StatusCode::FORBIDDEN,
                "machine authorization failed",
            );
            expect_json(call(&router, current(&owner)).await, StatusCode::OK);
            expect_json(
                call(&router, json_post(MACHINES, &rename, &owner, None)).await,
                StatusCode::OK,
            );
            let context = fixture
                .state
                .auth
                .as_ref()
                .unwrap_or_else(|| panic!("fixture authentication missing"))
                .authenticate(&HeaderMap::from_web_request(&current(&owner)), unix_ms())
                .unwrap_or_else(|error| panic!("could not capture live fixture context: {error}"));
            expire_sessions(&fixture);
            for request in [
                authenticated_get(MACHINES, &owner),
                current(&owner),
                json_post(MACHINES, &rename, &owner, None),
            ] {
                assert_error(
                    call(&router, request).await,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                );
            }
            // Exercise expiry after middleware has already captured a valid context.
            let list = machine_http::list(fixture.state.clone(), Some(context.clone())).await;
            let identify = machine_http::current(
                fixture.state.clone(),
                Some(context.clone()),
                HeaderMap::from_web_request(&current(&owner)),
            )
            .await;
            let mutation = machine_http::mutate(
                fixture.state.clone(),
                Some(context),
                json_post(MACHINES, &rename, &owner, None),
            )
            .await;
            for response in [list, identify, mutation] {
                assert_error(
                    response,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                );
            }
            let fresh = fresh_login(&fixture, &router).await;
            let retained = expect_json(call(&router, current(&fresh)).await, StatusCode::OK);
            assert_eq!(
                retained["machine"]["machine_id"],
                enrolled["machine"]["machine_id"]
            );
            expect_json(
                call(&router, json_post(MACHINES, &rename, &fresh, None)).await,
                StatusCode::OK,
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn staging_http_denials_are_independent_and_never_invoke_the_bridge() {
        runtime().block_on(async {
            use termdeck_web_auth::{SecretKind, SecretToken};

            const STAGING: &str = "/_termdeck/api/v1/client-files";
            let mut fixture = fixture(&["Owner", "Other login"]);
            // This fixture tests the HTTP-to-bridge boundary. Python storage is
            // exercised separately by check_client_files_integration.py.
            let bridge = fixture._directory.path().join("staging-fixture");
            let envelope = fixture._directory.path().join("bridge-envelope.json");
            let calls = fixture._directory.path().join("bridge-envelope.json.calls");
            fs::write(
                &bridge,
                "#!/bin/sh\nset -eu\n[ \"$1\" = client-files ]\ncat > \"$3\"\nprintf 'called\\n' >> \"$3.calls\"\nprintf '%s\\n' '{\"ok\":true,\"objects\":[]}'\n",
            )
            .unwrap_or_else(|error| panic!("could not write staging fixture: {error}"));
            fs::set_permissions(&bridge, fs::Permissions::from_mode(0o700))
                .unwrap_or_else(|error| panic!("could not protect staging fixture: {error}"));
            fixture.state.tab_actions = Some(Arc::new(
                super::TabActionService::new(bridge, envelope.clone(), Duration::from_secs(5))
                    .unwrap_or_else(|error| panic!("could not create staging bridge: {error}")),
            ));
            let router = build_router(fixture.state.clone());
            let owner = pair(&router, fixture.invitations[0].as_str()).await;
            let other = pair(&router, fixture.invitations[1].as_str()).await;
            let anonymous = csrf_cookies(None, &owner);
            let wrong_binding = csrf_cookies(Some(&owner), &other);
            let key = SecretToken::generate(SecretKind::Machine)
                .unwrap_or_else(|error| panic!("fixture randomness failed: {error}"));
            let enroll = serde_json::json!({
                "operation":"enroll", "request_id":"a".repeat(32),
                "credential":key.expose_secret(), "label":"Staging controls",
            });
            expect_json(
                call(
                    &router,
                    json_post("/_termdeck/api/v1/machines", &enroll, &owner, None),
                )
                .await,
                StatusCode::OK,
            );
            let list = serde_json::json!({"operation":"list"});
            for (cookies, csrf, status, message) in [
                (
                    &anonymous,
                    true,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                ),
                (&owner, false, StatusCode::FORBIDDEN, "request-forbidden"),
                (
                    &wrong_binding,
                    true,
                    StatusCode::FORBIDDEN,
                    "request-forbidden",
                ),
            ] {
                let mut request = json_post(STAGING, &list, cookies, Some(key.expose_secret()));
                if !csrf {
                    request.headers.remove(CSRF_HEADER_NAME);
                }
                assert_error(call(&router, request).await, status, message);
            }
            let mut malformed = json_post(STAGING, &list, &owner, Some(key.expose_secret()));
            malformed.body = Bytes::from_static(b"{");
            assert_error(
                call(&router, malformed).await,
                StatusCode::BAD_REQUEST,
                "invalid JSON",
            );
            let wrong_type = json_post(STAGING, &list, &owner, Some(key.expose_secret()))
                .with_header("content-type", "text/plain");
            assert_error(
                call(&router, wrong_type).await,
                StatusCode::BAD_REQUEST,
                "JSON required",
            );
            assert_error(
                call(
                    &router,
                    json_post(
                        STAGING,
                        &serde_json::json!({"operation":"resolve"}),
                        &owner,
                        Some(key.expose_secret()),
                    ),
                )
                .await,
                StatusCode::BAD_REQUEST,
                "invalid operation",
            );
            assert_error(
                call(&router, json_post(STAGING, &list, &owner, None)).await,
                StatusCode::FORBIDDEN,
                "machine authorization failed",
            );
            assert!(!calls.exists(), "a denied request reached the staging bridge");
            expect_json(
                call(
                    &router,
                    json_post(STAGING, &list, &owner, Some(key.expose_secret())),
                )
                .await,
                StatusCode::OK,
            );
            let recorded = fs::read_to_string(&envelope)
                .unwrap_or_else(|error| panic!("could not read staging envelope: {error}"));
            assert!(!recorded.contains(key.expose_secret()));
            let context = fixture
                .state
                .auth
                .as_ref()
                .unwrap_or_else(|| panic!("fixture authentication missing"))
                .authenticate(
                    &HeaderMap::from_web_request(&json_post(
                        STAGING,
                        &list,
                        &owner,
                        Some(key.expose_secret()),
                    )),
                    unix_ms(),
                )
                .unwrap_or_else(|error| panic!("could not capture staging session: {error}"));
            expire_sessions(&fixture);
            assert_error(
                call(
                    &router,
                    json_post(STAGING, &list, &owner, Some(key.expose_secret())),
                )
                .await,
                StatusCode::UNAUTHORIZED,
                "authentication-required",
            );
            let revalidated = super::staging_http::operate(
                fixture.state.clone(),
                Some(context),
                json_post(STAGING, &list, &owner, Some(key.expose_secret())),
            )
            .await;
            assert_error(
                revalidated,
                StatusCode::UNAUTHORIZED,
                "authentication-required",
            );
            assert_eq!(fs::read_to_string(&calls).unwrap_or_default(), "called\n");
            let fresh = fresh_login(&fixture, &router).await;
            expect_json(
                call(
                    &router,
                    json_post(STAGING, &list, &fresh, Some(key.expose_secret())),
                )
                .await,
                StatusCode::OK,
            );
            assert_eq!(
                fs::read_to_string(&calls).unwrap_or_default(),
                "called\ncalled\n"
            );

            // Explicit server directories use the same enrolled-machine
            // bridge as saved choices, including its independent auth gates.
            const MANAGEMENT: &str = "/_termdeck/api/v1/management";
            let directory_launch = serde_json::json!({
                "operation":"create-window", "request_id":"b".repeat(32),
                "workspace_path":"/server/project with spaces", "policy_revision":"unconfigured",
                "name":"Directory", "runtime":"shell", "tabs":["One"], "attachments":[],
            });
            let mut no_csrf =
                json_post(MANAGEMENT, &directory_launch, &fresh, Some(key.expose_secret()));
            no_csrf.headers.remove(CSRF_HEADER_NAME);
            assert_error(
                call(&router, no_csrf).await,
                StatusCode::FORBIDDEN,
                "request-forbidden",
            );
            assert_error(
                call(&router, json_post(MANAGEMENT, &directory_launch, &fresh, None)).await,
                StatusCode::FORBIDDEN,
                "machine authorization failed",
            );
            assert_eq!(
                fs::read_to_string(&calls).unwrap_or_default(),
                "called\ncalled\n"
            );
            expect_json(
                call(
                    &router,
                    json_post(
                        MANAGEMENT,
                        &directory_launch,
                        &fresh,
                        Some(key.expose_secret()),
                    ),
                )
                .await,
                StatusCode::OK,
            );
            let recorded: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(&envelope)
                    .unwrap_or_else(|error| panic!("could not read directory envelope: {error}")),
            )
            .unwrap_or_else(|error| panic!("invalid directory envelope: {error}"));
            assert_eq!(recorded["request"], directory_launch);
            assert!(recorded["actor"]["machine_id"].as_str().is_some());
            assert_eq!(
                fs::read_to_string(&calls).unwrap_or_default(),
                "called\ncalled\ncalled\n"
            );
        });
    }

    #[test]
    fn device_http_denials_preserve_the_selected_device() {
        runtime().block_on(async {
            const DEVICES: &str = "/_termdeck/api/v1/devices";
            let fixture = fixture(&["Owner", "Other login", "Selected device"]);
            let router = build_router(fixture.state.clone());
            let owner = pair(&router, fixture.invitations[0].as_str()).await;
            let other = pair(&router, fixture.invitations[1].as_str()).await;
            let selected = pair(&router, fixture.invitations[2].as_str()).await;
            let anonymous = csrf_cookies(None, &owner);
            let wrong_binding = csrf_cookies(Some(&owner), &other);
            let auth = fixture
                .state
                .auth
                .as_ref()
                .unwrap_or_else(|| panic!("fixture authentication missing"));
            let target = auth
                .authenticate(
                    &HeaderMap::from_web_request(&authenticated_get(SESSION_PATH, &selected)),
                    unix_ms(),
                )
                .unwrap_or_else(|error| panic!("could not identify selected device: {error}"));
            let revoke = format!("{DEVICES}/{}/revoke", target.device_id().as_str());
            let body = serde_json::json!({});
            assert_error(
                call(&router, authenticated_get(DEVICES, &anonymous)).await,
                StatusCode::UNAUTHORIZED,
                "authentication-required",
            );
            expect_json(
                call(&router, authenticated_get(DEVICES, &owner)).await,
                StatusCode::OK,
            );
            for (cookies, csrf, status, message) in [
                (
                    &anonymous,
                    true,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                ),
                (&owner, false, StatusCode::FORBIDDEN, "request-forbidden"),
                (
                    &wrong_binding,
                    true,
                    StatusCode::FORBIDDEN,
                    "request-forbidden",
                ),
            ] {
                let mut request = json_post(&revoke, &body, cookies, None);
                if !csrf {
                    request.headers.remove(CSRF_HEADER_NAME);
                }
                assert_error(call(&router, request).await, status, message);
                expect_json(
                    call(&router, authenticated_get(SESSION_PATH, &selected)).await,
                    StatusCode::OK,
                );
            }
            // The selected target is still present and unrevoked when the
            // requesting login expires; malformed IDs cannot mask this denial.
            expire_sessions(&fixture);
            for request in [
                authenticated_get(DEVICES, &owner),
                json_post(&revoke, &body, &owner, None),
            ] {
                assert_error(
                    call(&router, request).await,
                    StatusCode::UNAUTHORIZED,
                    "authentication-required",
                );
            }
            let records = auth
                .devices()
                .unwrap_or_else(|error| panic!("could not inspect selected device: {error}"));
            let retained = records
                .iter()
                .find(|record| record.device_id() == target.device_id())
                .unwrap_or_else(|| panic!("denied revocation removed the selected device"));
            assert!(retained.revoked_at_ms().is_none());
        });
    }

    #[test]
    fn terminal_http_unavailability_is_explicit_and_other_io_stays_redacted() {
        runtime().block_on(async {
            for (kind, status, message) in [
                (
                    std::io::ErrorKind::NotFound,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "tmux-unavailable",
                ),
                (
                    std::io::ErrorKind::ConnectionRefused,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "tmux-unavailable",
                ),
                (
                    std::io::ErrorKind::PermissionDenied,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal-error",
                ),
                (
                    std::io::ErrorKind::Other,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal-error",
                ),
            ] {
                let error = super::TerminalError::Io(std::io::Error::new(
                    kind,
                    "private runtime fixture path",
                ));
                let value = expect_json(super::terminal_error_response(error), status);
                assert_eq!(value, serde_json::json!({"error":message}));
            }
        });
    }

    #[test]
    fn archived_recordings_require_login_and_saved_membership_without_live_tmux() {
        runtime().block_on(async {
            let mut fixture = fixture(&["Owner"]);
            let root = fixture._directory.path().join("durability");
            let journal = super::output_journal::Journal::new(&root, "session-one")
                .unwrap_or_else(|error| panic!("journal fixture: {error}"));
            // Use shared async writer to exercise the durable publication path.
            let journal = Arc::new(std::sync::Mutex::new(journal));
            super::output_journal::append(&journal, b"saved private output", Some((80, 24)))
                .await
                .unwrap_or_else(|error| panic!("journal commit: {error}"));
            fixture.state.terminal = Some(Arc::new(
                super::TerminalService::new(
                    id(OwnerId::new("owner-test")),
                    PathBuf::from("/absent-tmux"),
                    Duration::from_millis(10),
                )
                .unwrap_or_else(|error| panic!("terminal fixture: {error}"))
                .with_output_journal(root),
            ));
            // This saved pane has no live tmux target at all.
            let window_id = id(WindowId::new("window-random"));
            let pane = PaneSnapshot::new(
                id(PaneId::new("pane-one")),
                Some(id(SessionId::new("session-one"))),
                "Missing app",
                "/tmp",
                PaneStatus::Missing,
                None,
                None,
            )
            .unwrap_or_else(|error| panic!("missing pane fixture: {error}"));
            let window = WindowSnapshot::new(
                window_id.clone(),
                "Random",
                WindowRoute::restored(window_id, "random")
                    .unwrap_or_else(|error| panic!("route: {error}")),
                vec![pane],
                None,
            )
            .unwrap_or_else(|error| panic!("window: {error}"));
            let snapshot = HostSnapshot::new(
                id(HostId::new("host-test")),
                id(OwnerId::new("owner-test")),
                2,
                unix_ms(),
                vec![window],
            )
            .unwrap_or_else(|error| panic!("snapshot: {error}"));
            fixture
                .state
                .cache
                .publish(
                    RenderedSnapshot::new(snapshot, None)
                        .unwrap_or_else(|error| panic!("render: {error}")),
                )
                .unwrap_or_else(|error| panic!("publish: {error}"));
            let router = build_router(fixture.state.clone());
            let path = "/_termdeck/api/v1/windows/random/panes/pane-one/recording";
            assert_error(
                call(&router, request("GET", path, Bytes::new())).await,
                StatusCode::UNAUTHORIZED,
                "authentication-required",
            );
            let cookies = pair(&router, fixture.invitations[0].as_str()).await;
            let req =
                request("GET", path, Bytes::new()).with_header("cookie", cookies.header.as_str());
            let value = expect_json(call(&router, req).await, StatusCode::OK);
            assert_eq!(
                value["events"][0]["data_hex"],
                "73617665642070726976617465206f7574707574"
            );
            let req = request(
                "GET",
                "/_termdeck/api/v1/windows/random/panes/other-tab/recording",
                Bytes::new(),
            )
            .with_header("cookie", cookies.header.as_str());
            assert_error(
                call(&router, req).await,
                StatusCode::NOT_FOUND,
                "pane-not-found",
            );
        });
    }

    #[test]
    fn clipboard_image_upload_enforces_auth_csrf_controller_and_chunking() {
        runtime().block_on(async {
            let mut fixture = fixture(&["Controller", "Viewer"]);
            let clip_root = fixture._directory.path().join("clipboard-images");
            fixture.state.terminal = Some(Arc::new(
                super::TerminalService::new(
                    id(OwnerId::new("owner-test")),
                    PathBuf::from("/absent-tmux"),
                    Duration::from_millis(10),
                )
                .unwrap_or_else(|error| panic!("terminal fixture: {error}"))
                .with_clipboard_images(clip_root.clone()),
            ));
            let router = build_router(fixture.state.clone());
            let path = "/_termdeck/api/v1/windows/random/panes/pane-one/clipboard-image";
            let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDRsample-png-payload";

            // Unauthenticated rejected.
            let unauth = unsafe_request("POST", path, png.as_slice(), None, false);
            assert_eq!(call(&router, unauth).await.status, StatusCode::UNAUTHORIZED);

            let controller = pair(&router, fixture.invitations[0].as_str()).await;
            let viewer = pair(&router, fixture.invitations[1].as_str()).await;

            // Missing CSRF rejected.
            let no_csrf = unsafe_request("POST", path, png.as_slice(), Some(&controller), false);
            assert_eq!(call(&router, no_csrf).await.status, StatusCode::FORBIDDEN);

            // Non-controller rejected (409 Conflict).
            let not_ctrl = unsafe_request("POST", path, png.as_slice(), Some(&controller), true);
            assert_error(
                call(&router, not_ctrl).await,
                StatusCode::CONFLICT,
                "not-controller",
            );

            // Acquire control for controller device.
            let acq = unsafe_request(
                "POST",
                "/_termdeck/api/v1/windows/random/panes/pane-one/control",
                r#"{"takeover":true}"#,
                Some(&controller),
                true,
            )
            .with_header("content-type", "application/json");
            assert_eq!(call(&router, acq).await.status, StatusCode::OK);

            // Passive viewer still rejected (409 Conflict).
            let viewer_post = unsafe_request("POST", path, png.as_slice(), Some(&viewer), true);
            assert_error(
                call(&router, viewer_post).await,
                StatusCode::CONFLICT,
                "not-controller",
            );

            // Invalid magic bytes rejected (400).
            let bad = unsafe_request("POST", path, &b"NOT_AN_IMAGE"[..], Some(&controller), true);
            assert_error(
                call(&router, bad).await,
                StatusCode::BAD_REQUEST,
                "unsupported-image-format",
            );

            // Oversized single chunk (>1 MiB) rejected (413).
            let mut oversized =
                vec![0x42_u8; super::clipboard_image::MAX_CLIPBOARD_IMAGE_CHUNK_BYTES + 1];
            oversized[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            let too_big = unsafe_request("POST", path, oversized, Some(&controller), true);
            assert_eq!(
                call(&router, too_big).await.status,
                StatusCode::PAYLOAD_TOO_LARGE
            );

            // Valid single-shot PNG upload succeeds with 0600 file on disk + forwarded prefix works.
            let ok_req = unsafe_request("POST", path, png.as_slice(), Some(&controller), true)
                .with_header("x-forwarded-prefix", "/t1000")
                .with_header("x-forwarded-proto", "https")
                .with_header("x-forwarded-host", "maxchat.semiotech.org");
            let ok_json = expect_json(call(&router, ok_req).await, StatusCode::OK);
            assert_eq!(ok_json["ok"], true);
            assert_eq!(ok_json["media_type"], "image/png");
            let saved_path = PathBuf::from(
                ok_json["path"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing saved path")),
            );
            assert!(saved_path.starts_with(&clip_root));
            assert_eq!(
                fs::read(&saved_path).unwrap_or_else(|error| panic!("read saved png: {error}")),
                png
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(&saved_path)
                        .unwrap_or_else(|error| panic!("metadata saved png: {error}"))
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }

            // Chunked >1.2 MiB PNG upload succeeds across two 1 MiB-bounded requests.
            let mut big_png = vec![0x7a_u8; 1_250_000];
            big_png[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
            let upload_id = "00112233445566778899aabbccddeeff";
            let c1 = unsafe_request(
                "POST",
                path,
                big_png[..1_000_000].to_vec(),
                Some(&controller),
                true,
            )
            .with_header("x-termdeck-upload-id", upload_id)
            .with_header("x-termdeck-upload-offset", "0")
            .with_header("x-termdeck-upload-final", "0");
            let r1 = expect_json(call(&router, c1).await, StatusCode::OK);
            assert_eq!(r1["received"], 1_000_000);

            let c2 = unsafe_request(
                "POST",
                path,
                big_png[1_000_000..].to_vec(),
                Some(&controller),
                true,
            )
            .with_header("x-termdeck-upload-id", upload_id)
            .with_header("x-termdeck-upload-offset", "1000000")
            .with_header("x-termdeck-upload-final", "1");
            let r2 = expect_json(call(&router, c2).await, StatusCode::OK);
            assert_eq!(r2["ok"], true);
            assert_eq!(r2["bytes"], 1_250_000);
            let big_path = PathBuf::from(
                r2["path"]
                    .as_str()
                    .unwrap_or_else(|| panic!("missing chunked path")),
            );
            assert_eq!(
                fs::read(&big_path).unwrap_or_else(|error| panic!("read chunked png: {error}")),
                big_png
            );
        });
    }

    #[cfg(unix)]
    #[test]
    fn missing_managed_socket_returns_explicit_http_unavailable_without_starting_tmux() {
        use std::os::unix::fs::MetadataExt;

        const CHILD_ROOT: &str = "TERMDECK_HTTP_MISSING_SOCKET_TEST_ROOT";
        const TEST_NAME: &str = "auth_integration_tests::missing_managed_socket_returns_explicit_http_unavailable_without_starting_tmux";
        let Some(child_root) = std::env::var_os(CHILD_ROOT) else {
            // Isolate the process-wide runtime admission OnceLock and environment
            // from concurrent tests; no process-global environment is changed here.
            let directory = TestDirectory::new("missing-socket");
            let tmux_root = directory.path().join("tmux");
            DirBuilder::new()
                .mode(0o700)
                .create(&tmux_root)
                .unwrap_or_else(|error| {
                    panic!("could not create managed runtime fixture: {error}")
                });
            let executable = directory.path().join("tmux-fixture");
            fs::write(
                &executable,
                "#!/bin/sh\nprintf 'unexpected tmux invocation\\n' > \"$0.called\"\nexit 0\n",
            )
            .unwrap_or_else(|error| panic!("could not write tmux fixture: {error}"));
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o700))
                .unwrap_or_else(|error| panic!("could not protect tmux fixture: {error}"));
            let metadata = fs::metadata(&tmux_root).unwrap_or_else(|error| {
                panic!("could not inspect managed runtime fixture: {error}")
            });
            let current_exe = std::env::current_exe()
                .unwrap_or_else(|error| panic!("could not locate test executable: {error}"));
            let output = std::process::Command::new(current_exe)
                .args(["--exact", TEST_NAME, "--nocapture"])
                .env(CHILD_ROOT, directory.path())
                .env("TERMDECK_STATE_ROOT", directory.path())
                .env("TERMDECK_TMUX_RUNTIME", &tmux_root)
                .env("TMUX_TMPDIR", &tmux_root)
                .env(
                    "TERMDECK_TMUX_IDENTITY",
                    format!("{}:{}:{}", metadata.dev(), metadata.ino(), metadata.uid()),
                )
                .env_remove("TMUX")
                .env_remove("TMUX_PANE")
                .output()
                .unwrap_or_else(|error| {
                    panic!("could not run isolated managed-runtime test: {error}")
                });
            assert!(
                output.status.success(),
                "isolated managed-runtime test failed:\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(!directory.path().join("tmux-fixture.called").exists());
            assert!(!tmux_root.join(format!("tmux-{}", metadata.uid())).exists());
            assert_eq!(
                fs::read(directory.path().join("http-unavailable-verified")).unwrap_or_default(),
                b"verified",
                "the isolated child must execute all HTTP assertions",
            );
            return;
        };
        let root = PathBuf::from(child_root);
        super::tmux_runtime::initialize().unwrap_or_else(|error| {
            panic!("missing socket should still admit safe runtime metadata: {error}")
        });
        runtime().block_on(async {
            let fixture = fixture(&["Owner"]);
            let router = build_router(fixture.state.clone());
            let cookies = pair(&router, fixture.invitations[0].as_str()).await;
            let saved = expect_json(
                call(
                    &router,
                    authenticated_get("/_termdeck/api/v1/snapshot", &cookies),
                )
                .await,
                StatusCode::OK,
            );
            assert!(saved.to_string().contains("pane-one"));
            const PANE: &str = "/_termdeck/api/v1/windows/random/panes/pane-one";
            for operation in ["capture", "input/text", "input/key"] {
                let mut state = fixture.state.clone();
                state.terminal = Some(Arc::new(
                    super::TerminalService::new(
                        id(OwnerId::new("owner-test")),
                        root.join("tmux-fixture"),
                        Duration::from_secs(2),
                    )
                    .unwrap_or_else(|error| panic!("could not create terminal fixture: {error}")),
                ));
                let router = build_router(state);
                let request = if operation == "capture" {
                    authenticated_get(&format!("{PANE}/capture"), &cookies)
                } else {
                    let control = expect_json(
                        call(
                            &router,
                            json_post(
                                &format!("{PANE}/control"),
                                &serde_json::json!({}),
                                &cookies,
                                None,
                            ),
                        )
                        .await,
                        StatusCode::OK,
                    );
                    let body = if operation == "input/text" {
                        serde_json::json!({"sequence":control["next_sequence"], "text":"fixture input"})
                    } else {
                        serde_json::json!({"sequence":control["next_sequence"], "key":"enter"})
                    };
                    json_post(&format!("{PANE}/{operation}"), &body, &cookies, None)
                };
                assert_error(
                    call(&router, request).await,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "tmux-unavailable",
                );
                let preserved = expect_json(
                    call(
                        &router,
                        authenticated_get("/_termdeck/api/v1/snapshot", &cookies),
                    )
                    .await,
                    StatusCode::OK,
                );
                assert_eq!(preserved, saved);
                assert!(!root.join("tmux-fixture.called").exists());
            }
        });
        fs::write(root.join("http-unavailable-verified"), b"verified")
            .unwrap_or_else(|error| panic!("could not record isolated HTTP assertions: {error}"));
    }

    #[test]
    fn device_listing_and_revocation_invalidate_only_the_selected_device() {
        runtime().block_on(async {
            let fixture = fixture(&["Laptop", "Phone"]);
            let router = build_router(fixture.state.clone());
            let laptop = pair(&router, fixture.invitations[0].as_str()).await;
            let phone = pair(&router, fixture.invitations[1].as_str()).await;
            let devices = call(
                &router,
                authenticated_get("/_termdeck/api/v1/devices", &laptop),
            )
            .await;
            assert_eq!(devices.status, StatusCode::OK);
            let payload: serde_json::Value = serde_json::from_str(body_text(devices).as_str())
                .unwrap_or_else(|error| panic!("invalid devices JSON: {error}"));
            let entries = payload["devices"]
                .as_array()
                .unwrap_or_else(|| panic!("devices JSON is not an array"));
            assert_eq!(entries.len(), 2);
            let current_id = entries
                .iter()
                .find(|entry| entry["current"] == true)
                .and_then(|entry| entry["device_id"].as_str())
                .unwrap_or_else(|| panic!("missing current device"));
            let phone_id = entries
                .iter()
                .find(|entry| entry["label"] == "Phone")
                .and_then(|entry| entry["device_id"].as_str())
                .unwrap_or_else(|| panic!("missing phone device"));
            assert_ne!(current_id, phone_id);

            let revoke_phone = call(
                &router,
                unsafe_request(
                    "POST",
                    format!("/_termdeck/api/v1/devices/{phone_id}/revoke").as_str(),
                    Bytes::new(),
                    Some(&laptop),
                    true,
                ),
            )
            .await;
            assert_eq!(revoke_phone.status, StatusCode::OK);
            let phone_session = call(
                &router,
                authenticated_get("/_termdeck/api/v1/session", &phone),
            )
            .await;
            assert_eq!(phone_session.status, StatusCode::UNAUTHORIZED);
            let laptop_session = call(
                &router,
                authenticated_get("/_termdeck/api/v1/session", &laptop),
            )
            .await;
            assert_eq!(laptop_session.status, StatusCode::OK);

            let revoke_self = call(
                &router,
                unsafe_request(
                    "POST",
                    format!("/_termdeck/api/v1/devices/{current_id}/revoke").as_str(),
                    Bytes::new(),
                    Some(&laptop),
                    true,
                ),
            )
            .await;
            assert_eq!(revoke_self.status, StatusCode::OK);
            assert_eq!(revoke_self.set_cookies.len(), 2);
            let laptop_revoked = call(
                &router,
                authenticated_get("/_termdeck/api/v1/session", &laptop),
            )
            .await;
            assert_eq!(laptop_revoked.status, StatusCode::UNAUTHORIZED);
        });
    }

    #[test]
    fn authentication_configuration_and_parsers_fail_closed() {
        let home = PathBuf::from("/tmp/termdeck-auth-config-home");
        let auth_directory = "/tmp/termdeck-auth-config-home/auth";
        let missing_opt_in = ServerConfig::parse_with_home(
            [OsString::from("--auth-dir"), OsString::from(auth_directory)],
            home.clone(),
        );
        assert!(matches!(
            missing_opt_in,
            Err(ServerError::InsecureLoopbackAuthRequiresOptIn)
        ));
        let missing_directory = ServerConfig::parse_with_home(
            [OsString::from("--allow-insecure-loopback-auth")],
            home.clone(),
        );
        assert!(matches!(
            missing_directory,
            Err(ServerError::AuthDirectoryRequired)
        ));
        let enabled = ServerConfig::parse_with_home(
            [
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--allow-insecure-loopback-auth"),
            ],
            home.clone(),
        );
        assert!(matches!(
            enabled,
            Ok(ConfigAction::Run(config)) if config.authentication_enabled()
        ));
        let invitation = ServerConfig::parse_with_home(
            [
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--create-invitation"),
                OsString::from("Laptop"),
            ],
            home.clone(),
        );
        assert!(matches!(invitation, Ok(ConfigAction::CreateInvitation(_))));
        let set_password = ServerConfig::parse_with_home(
            [
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--set-password-stdin"),
            ],
            home.clone(),
        );
        assert!(matches!(set_password, Ok(ConfigAction::SetPassword(_))));
        let set_password_no_dir =
            ServerConfig::parse_with_home([OsString::from("--set-password-stdin")], home.clone());
        assert!(matches!(
            set_password_no_dir,
            Err(ServerError::AuthDirectoryRequired)
        ));
        let set_password_conflict = ServerConfig::parse_with_home(
            [
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--create-invitation"),
                OsString::from("Laptop"),
                OsString::from("--set-password-stdin"),
            ],
            home.clone(),
        );
        assert!(matches!(
            set_password_conflict,
            Err(ServerError::ConflictingArguments(_, _))
        ));
        let set_password_dup = ServerConfig::parse_with_home(
            [
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--set-password-stdin"),
                OsString::from("--set-password-stdin"),
            ],
            home.clone(),
        );
        assert!(matches!(
            set_password_dup,
            Err(ServerError::DuplicateArgument("--set-password-stdin"))
        ));
        let lan = ServerConfig::parse_with_home(
            [
                OsString::from("--listen"),
                OsString::from("0.0.0.0:7391"),
                OsString::from("--auth-dir"),
                OsString::from(auth_directory),
                OsString::from("--allow-insecure-loopback-auth"),
            ],
            home,
        );
        assert!(matches!(
            lan,
            Err(ServerError::NonLoopbackRequiresAuthentication(_))
        ));
        assert!(parse_pairing_form(b"invitation=tdi1_abc&extra=value").is_err());
        assert!(parse_pairing_form(b"invitation=one&invitation=two").is_err());
        assert!(!loopback_authority("127.0.0.1:bad"));
        assert!(!loopback_authority("127.0.0.1:7391:80"));
        assert!(!loopback_authority("localhost@evil.example"));
        assert!(loopback_authority("[::1]:7391"));

        let parent = TestDirectory::new("directory-parent");
        let created = parent.path().join("auth");
        ensure_auth_directory(&created)
            .unwrap_or_else(|error| panic!("could not create secure auth directory: {error}"));
        #[cfg(unix)]
        {
            let mode = fs::metadata(&created)
                .unwrap_or_else(|error| panic!("could not inspect auth directory: {error}"))
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[test]
    fn memlock_future_requires_sufficient_rlimit() {
        let capped = "\
Limit                     Soft Limit           Hard Limit           Units
Max open files            1024                 8192                 files
Max locked memory         67108864             67108864             bytes
";
        assert!(!super::parse_memlock_allows_future(capped));

        let unlimited = "\
Limit                     Soft Limit           Hard Limit           Units
Max locked memory         unlimited            unlimited            bytes
";
        assert!(super::parse_memlock_allows_future(unlimited));

        let exact_4g =
            "Max locked memory         4294967296           4294967296           bytes\n";
        assert!(super::parse_memlock_allows_future(exact_4g));

        let below_4g =
            "Max locked memory         4294967295           4294967295           bytes\n";
        assert!(!super::parse_memlock_allows_future(below_4g));

        assert!(!super::parse_memlock_allows_future(""));
        assert!(!super::parse_memlock_allows_future("Max locked memory\n"));
    }

    #[test]
    fn set_owner_password_from_reader_rotates_and_preserves_sessions() {
        let dir = TestDirectory::new("set-password-stdin");
        let auth_dir = dir.path().join("auth");
        let host =
            HostId::new("host-rotate").unwrap_or_else(|error| panic!("invalid host id: {error}"));
        let owner = OwnerId::new("owner-rotate")
            .unwrap_or_else(|error| panic!("invalid owner id: {error}"));
        let config = super::SetPasswordConfig {
            auth_directory: auth_dir.clone(),
            host_id: host.clone(),
            owner_id: owner.clone(),
        };
        super::set_owner_password_from_reader(config.clone(), b"initial-secret-1\n".as_slice())
            .unwrap_or_else(|error| panic!("initial password setup failed: {error}"));

        let pw_store = super::OwnerPasswordStore::new(&auth_dir, host.clone(), owner.clone())
            .unwrap_or_else(|error| panic!("could not open password store: {error}"));
        let proof = pw_store
            .verify("initial-secret-1")
            .unwrap_or_else(|error| panic!("initial password verify failed: {error}"));
        let auth_store = AuthStore::open_or_create(
            &auth_dir,
            host.clone(),
            owner.clone(),
            unix_ms(),
            AuthLimits::default(),
        )
        .unwrap_or_else(|error| panic!("could not open auth store: {error}"));
        let session = auth_store
            .create_password_session(&proof, "Laptop", unix_ms(), 60_000)
            .unwrap_or_else(|error| panic!("could not create device session: {error}"));

        super::set_owner_password_from_reader(config.clone(), b"rotated-secret-2\r\n".as_slice())
            .unwrap_or_else(|error| panic!("password rotation failed: {error}"));
        assert!(pw_store.verify("rotated-secret-2").is_ok());
        assert!(matches!(
            pw_store.verify("initial-secret-1"),
            Err(super::PasswordError::Unauthenticated)
        ));
        assert!(
            auth_store
                .authenticate(session.session_secret().expose_secret(), unix_ms())
                .is_ok()
        );

        let bad_host = super::SetPasswordConfig {
            auth_directory: auth_dir,
            host_id: HostId::new("wrong-host")
                .unwrap_or_else(|error| panic!("invalid host id: {error}")),
            owner_id: owner,
        };
        assert!(
            super::set_owner_password_from_reader(bad_host, b"another-secret-3".as_slice())
                .is_err()
        );
        assert!(pw_store.verify("rotated-secret-2").is_ok());
    }
}
