use base64::Engine as _;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::env;
use std::ffi::{CStr, CString};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PREFIX: &[u8] = b"\x1b]52;";
const MAX_PAYLOAD_B64: usize = 4 * 1024 * 1024;
const POLL_TIMEOUT_MS: i32 = 250;
const IO_BUF_SIZE: usize = 65_536;
const MAX_QUEUE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;

const SUBCOMMANDS: &[&str] = &[
    "run",
    "api",
    "serve",
    "models",
    "mcp",
    "auth",
    "service",
    "debug",
    "paths",
    "uninstall",
    "install",
    "completions",
    "completion",
    "help",
    "version",
];

static GOT_WINCH: AtomicBool = AtomicBool::new(false);
static GOT_FATAL_SIG: AtomicI32 = AtomicI32::new(0);

extern "C" fn handle_winch(_sig: libc::c_int) {
    GOT_WINCH.store(true, Ordering::SeqCst);
}

extern "C" fn handle_fatal(sig: libc::c_int) {
    GOT_FATAL_SIG.store(sig, Ordering::SeqCst);
}

fn home_dir() -> PathBuf {
    env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/home/arch"))
}

fn real_exe_path() -> PathBuf {
    home_dir().join(".npm-global/lib/node_modules/@opencode/cli/bin/opencode.exe")
}

fn bridge_path() -> PathBuf {
    home_dir().join(".local/libexec/arch-clipboard-client")
}

fn log_path() -> PathBuf {
    let state_home = env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".local/state"));
    state_home
        .join("opencode")
        .join("opencode2")
        .join("osc52-relay.log")
}

fn log_event(event: &str, detail: &str) {
    // Never block interactive PTY startup, I/O, or exit on slow /home HDD writes.
    let path = log_path();
    let line = format!(
        "{event}\t{}\n",
        detail.chars().take(400).collect::<String>()
    );
    let _ = thread::Builder::new()
        .name("osc52-log".into())
        .spawn(move || {
            if let Some(parent) = path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Ok(meta) = fs::metadata(&path)
                && meta.len() > MAX_LOG_BYTES
                && let Ok(f) = OpenOptions::new().write(true).truncate(true).open(&path)
            {
                drop(f);
            }
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
                let _ = f.write_all(line.as_bytes());
            }
        });
}

fn partial_prefix_length(buffer: &[u8], prefix: &[u8]) -> usize {
    let max_len = buffer.len().min(prefix.len().saturating_sub(1));
    for len in (1..=max_len).rev() {
        if buffer.ends_with(&prefix[..len]) {
            return len;
        }
    }
    0
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapState {
    Normal,
    Selector,
    Payload,
}

struct Osc52Tapper<FP, FC> {
    state: TapState,
    buf: Vec<u8>,
    field: Vec<u8>,
    on_passthrough: FP,
    on_payload: FC,
}

impl<FP, FC> Osc52Tapper<FP, FC>
where
    FP: FnMut(&[u8]),
    FC: FnMut(Vec<u8>),
{
    fn new(on_passthrough: FP, on_payload: FC) -> Self {
        Self {
            state: TapState::Normal,
            buf: Vec::with_capacity(IO_BUF_SIZE),
            field: Vec::new(),
            on_passthrough,
            on_payload,
        }
    }

    fn feed(&mut self, data: &[u8]) {
        // Fast path: Normal state with empty carry buffer and no ESC byte in chunk.
        if self.state == TapState::Normal && self.buf.is_empty() && !data.contains(&0x1b) {
            if !data.is_empty() {
                (self.on_passthrough)(data);
            }
            return;
        }
        self.buf.extend_from_slice(data);
        loop {
            match self.state {
                TapState::Normal => {
                    if let Some(idx) = find_subslice(&self.buf, PREFIX) {
                        if idx > 0 {
                            (self.on_passthrough)(&self.buf[..idx]);
                        }
                        self.buf.drain(..idx + PREFIX.len());
                        self.state = TapState::Selector;
                        self.field.clear();
                        continue;
                    }
                    let keep = partial_prefix_length(&self.buf, PREFIX);
                    if self.buf.len() > keep {
                        let emit_len = self.buf.len() - keep;
                        (self.on_passthrough)(&self.buf[..emit_len]);
                        self.buf.drain(..emit_len);
                    }
                    break;
                }
                TapState::Selector => {
                    if let Some(j) = self.buf.iter().position(|&b| b == b';') {
                        self.buf.drain(..=j);
                        self.state = TapState::Payload;
                        self.field.clear();
                        continue;
                    }
                    if self.buf.len() > MAX_PAYLOAD_B64 {
                        let mut out = Vec::with_capacity(PREFIX.len() + self.buf.len());
                        out.extend_from_slice(PREFIX);
                        out.extend_from_slice(&self.buf);
                        (self.on_passthrough)(&out);
                        self.buf.clear();
                        self.state = TapState::Normal;
                    }
                    break;
                }
                TapState::Payload => {
                    let bel = self.buf.iter().position(|&b| b == 0x07);
                    let st = find_subslice(&self.buf, b"\x1b\\");
                    let term = match (bel, st) {
                        (Some(b), Some(s)) if b < s => Some((b, 1usize)),
                        (Some(b), None) => Some((b, 1usize)),
                        (_, Some(s)) => Some((s, 2usize)),
                        (None, None) => None,
                    };
                    if let Some((end, term_len)) = term {
                        self.field.extend_from_slice(&self.buf[..end]);
                        let payload = std::mem::take(&mut self.field);
                        self.buf.drain(..end + term_len);
                        self.state = TapState::Normal;
                        (self.on_payload)(payload);
                        continue;
                    }
                    if self.field.len() + self.buf.len() > MAX_PAYLOAD_B64 {
                        let mut out = Vec::with_capacity(
                            PREFIX.len() + self.field.len() + 1 + self.buf.len(),
                        );
                        out.extend_from_slice(PREFIX);
                        out.extend_from_slice(&self.field);
                        out.push(b';');
                        out.extend_from_slice(&self.buf);
                        (self.on_passthrough)(&out);
                        self.buf.clear();
                        self.field.clear();
                        self.state = TapState::Normal;
                    } else {
                        // Keep a trailing 0x1b byte in buf in case "\x1b\\" splits across chunks.
                        if self.buf.ends_with(&[0x1b]) {
                            let take_len = self.buf.len() - 1;
                            if take_len > 0 {
                                self.field.extend_from_slice(&self.buf[..take_len]);
                                self.buf.drain(..take_len);
                            }
                        } else {
                            self.field.extend_from_slice(&self.buf);
                            self.buf.clear();
                        }
                    }
                    break;
                }
            }
        }
    }

    fn flush(&mut self) {
        if !self.buf.is_empty() {
            if self.state == TapState::Normal {
                (self.on_passthrough)(&self.buf);
            } else {
                let mut out = Vec::with_capacity(PREFIX.len() + self.buf.len());
                out.extend_from_slice(PREFIX);
                out.extend_from_slice(&self.buf);
                (self.on_passthrough)(&out);
            }
            self.buf.clear();
        }
    }
}

fn decode_osc52_payload(payload_b64: &[u8]) -> Result<String, base64::DecodeError> {
    let cleaned: Vec<u8> = payload_b64
        .iter()
        .copied()
        .filter(|&b| b != b'\n' && b != b'\r')
        .collect();
    let engine = base64::engine::general_purpose::STANDARD;
    let decoded = match engine.decode(&cleaned) {
        Ok(v) => v,
        Err(_) => base64::engine::general_purpose::STANDARD_NO_PAD.decode(&cleaned)?,
    };
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

fn spawn_clipboard_push(payload_b64: Vec<u8>, pending: &Arc<Mutex<VecDeque<Arc<AtomicBool>>>>) {
    let bridge = bridge_path();
    let done = Arc::new(AtomicBool::new(false));
    let done_clone = Arc::clone(&done);
    let _ = thread::Builder::new()
        .name("osc52-clip".into())
        .spawn(move || {
            let _finish = FinishFlag(done_clone);
            let text = match decode_osc52_payload(&payload_b64) {
                Ok(t) => t,
                Err(err) => {
                    log_event("osc52-decode-failed", &format!("{err:?}"));
                    return;
                }
            };
            if text.trim().is_empty() {
                log_event("osc52-empty", "");
                return;
            }
            let spawn = Command::new(&bridge)
                .args(["write", "clipboard", "text/plain"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            match spawn {
                Ok(mut child) => {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(text.as_bytes());
                    }
                    let deadline = Instant::now() + Duration::from_secs(30);
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) => {
                                let preview: String = text.chars().take(120).collect();
                                log_event("osc52-pushed", &preview);
                                return;
                            }
                            Ok(None) => {
                                if Instant::now() >= deadline {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    log_event("osc52-push-failed", "timeout");
                                    return;
                                }
                                thread::sleep(Duration::from_millis(20));
                            }
                            Err(err) => {
                                log_event("osc52-push-failed", &format!("{err:?}"));
                                return;
                            }
                        }
                    }
                }
                Err(err) => {
                    log_event("osc52-push-failed", &format!("{err:?}"));
                }
            }
        });
    if let Ok(mut q) = pending.lock() {
        while q.len() >= 8 {
            let _ = q.pop_front();
        }
        q.push_back(done);
    }
}

struct FinishFlag(Arc<AtomicBool>);
impl Drop for FinishFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn set_nonblocking(fd: RawFd) -> Option<libc::c_int> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return None;
    }
    if (flags & libc::O_NONBLOCK) == 0 {
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }
    Some(flags)
}

fn restore_fd_flags(fd: RawFd, saved: Option<libc::c_int>) {
    if let Some(flags) = saved {
        unsafe {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags);
        }
    }
}

fn drain_nonblocking_fd(fd: RawFd, queue: &mut VecDeque<u8>) -> bool {
    while !queue.is_empty() {
        let (front, _) = queue.as_slices();
        if front.is_empty() {
            queue.make_contiguous();
            continue;
        }
        let rc = unsafe { libc::write(fd, front.as_ptr().cast(), front.len()) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return true;
            }
            return false;
        }
        if rc == 0 {
            return false;
        }
        let n = usize::try_from(rc).unwrap_or(0);
        queue.drain(..n);
    }
    true
}

fn write_all_fd(fd: RawFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let rc = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if rc == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "short write"));
        }
        let n = usize::try_from(rc).unwrap_or(0);
        data = &data[n..];
    }
    Ok(())
}

fn exec_direct(exe: &Path, args: &[String]) -> ! {
    let exe_c = CString::new(exe.to_string_lossy().as_bytes())
        .unwrap_or_else(|_| CString::new("/bin/false").unwrap_or_default());
    let mut argv_c: Vec<CString> = Vec::with_capacity(args.len() + 1);
    argv_c.push(exe_c.clone());
    for a in args {
        if let Ok(c) = CString::new(a.as_bytes()) {
            argv_c.push(c);
        }
    }
    let mut ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    unsafe {
        libc::execvp(exe_c.as_ptr(), ptrs.as_ptr());
        libc::_exit(127);
    }
}

fn install_signal(sig: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as libc::sighandler_t;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(sig, &sa, std::ptr::null_mut());
    }
}

fn restore_termios(fd: RawFd, saved: &Option<libc::termios>) {
    if let Some(attrs) = saved {
        unsafe {
            let _ = libc::tcsetattr(fd, libc::TCSADRAIN, attrs);
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let test_child = env::var("OC_RELAY_TEST_CHILD")
        .ok()
        .filter(|s| !s.is_empty());

    let (cmd_exe, cmd_args): (PathBuf, Vec<String>) = if let Some(ref tc) = test_child {
        let preview: String = tc.chars().take(120).collect();
        log_event("test-mode", &preview);
        (PathBuf::from("/bin/sh"), vec!["-c".into(), tc.clone()])
    } else {
        let exe = real_exe_path();
        if args
            .first()
            .is_some_and(|first| SUBCOMMANDS.contains(&first.as_str()))
        {
            exec_direct(&exe, &args);
        }
        let is_tty = unsafe {
            libc::isatty(libc::STDIN_FILENO) == 1 && libc::isatty(libc::STDOUT_FILENO) == 1
        };
        if !is_tty {
            exec_direct(&exe, &args);
        }
        (exe, args)
    };

    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let open_rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if open_rc != 0 {
        std::process::exit(1);
    }

    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0 {
        unsafe {
            let _ = libc::ioctl(slave, libc::TIOCSWINSZ, &ws);
        }
    }

    // Prepare child exec strings before fork to remain async-signal-safe after fork.
    let exe_c = CString::new(cmd_exe.to_string_lossy().as_bytes())
        .unwrap_or_else(|_| CString::new("/bin/false").unwrap_or_default());
    let mut argv_c: Vec<CString> = Vec::with_capacity(cmd_args.len() + 1);
    argv_c.push(exe_c.clone());
    for a in &cmd_args {
        if let Ok(c) = CString::new(a.as_bytes()) {
            argv_c.push(c);
        }
    }
    let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|c| c.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    // Strip TMUX and TMUX_PANE so OpenCode keeps synchronized output enabled.
    let mut env_c: Vec<CString> = Vec::new();
    for (k, v) in env::vars_os() {
        if k == "TMUX" || k == "TMUX_PANE" {
            continue;
        }
        let mut entry = k.to_string_lossy().into_owned();
        entry.push('=');
        entry.push_str(&v.to_string_lossy());
        if let Ok(c) = CString::new(entry) {
            env_c.push(c);
        }
    }
    let mut env_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|c| c.as_ptr()).collect();
    env_ptrs.push(std::ptr::null());

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        std::process::exit(1);
    }
    if pid == 0 {
        unsafe {
            libc::close(master);
            libc::setsid();
            let _ = libc::ioctl(slave, libc::TIOCSCTTY, 0);
            libc::dup2(slave, 0);
            libc::dup2(slave, 1);
            libc::dup2(slave, 2);
            if slave > 2 {
                libc::close(slave);
            }
            libc::execvpe(exe_c.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            let _ = CStr::from_ptr(exe_c.as_ptr());
            libc::_exit(127);
        }
    }

    unsafe {
        libc::close(slave);
    }

    let saved_attrs: Option<libc::termios> = if unsafe { libc::isatty(libc::STDIN_FILENO) == 1 } {
        let mut attrs: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut attrs) } == 0 {
            let mut raw = attrs;
            unsafe {
                libc::cfmakeraw(&mut raw);
                let _ = libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
            }
            Some(attrs)
        } else {
            None
        }
    } else {
        None
    };

    install_signal(libc::SIGINT, handle_fatal);
    install_signal(libc::SIGTERM, handle_fatal);
    install_signal(libc::SIGHUP, handle_fatal);
    install_signal(libc::SIGWINCH, handle_winch);

    let saved_stdin_flags = set_nonblocking(libc::STDIN_FILENO);
    let saved_stdout_flags = set_nonblocking(libc::STDOUT_FILENO);
    let _ = set_nonblocking(master);

    let pending: Arc<Mutex<VecDeque<Arc<AtomicBool>>>> = Arc::new(Mutex::new(VecDeque::new()));
    let pending_push = Arc::clone(&pending);

    let to_stdout: Rc<RefCell<VecDeque<u8>>> = Rc::new(RefCell::new(VecDeque::with_capacity(IO_BUF_SIZE)));
    let to_stdout_cb = Rc::clone(&to_stdout);
    let mut to_master: VecDeque<u8> = VecDeque::with_capacity(IO_BUF_SIZE);

    let mut parser = Osc52Tapper::new(
        move |chunk: &[u8]| {
            let mut q = to_stdout_cb.borrow_mut();
            q.extend(chunk);
        },
        move |payload: Vec<u8>| {
            spawn_clipboard_push(payload, &pending_push);
        },
    );

    let mut stdin_open = true;
    let mut stdout_open = true;
    let mut master_eof = false;
    let mut exit_code: i32 = 0;
    let mut exited = false;
    let mut buf = [0u8; IO_BUF_SIZE];

    loop {
        let fatal = GOT_FATAL_SIG.load(Ordering::SeqCst);
        if fatal != 0 {
            restore_fd_flags(libc::STDIN_FILENO, saved_stdin_flags);
            restore_fd_flags(libc::STDOUT_FILENO, saved_stdout_flags);
            restore_termios(libc::STDIN_FILENO, &saved_attrs);
            unsafe {
                libc::kill(pid, libc::SIGHUP);
                libc::signal(fatal, libc::SIG_DFL);
                libc::kill(libc::getpid(), fatal);
            }
            break;
        }
        if GOT_WINCH.swap(false, Ordering::SeqCst) {
            let mut cur_ws: libc::winsize = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut cur_ws) } == 0 {
                unsafe {
                    let _ = libc::ioctl(master, libc::TIOCSWINSZ, &cur_ws);
                    let _ = libc::kill(pid, libc::SIGWINCH);
                }
            }
        }
        if !exited {
            let mut wstatus: libc::c_int = 0;
            let dead = unsafe { libc::waitpid(pid, &mut wstatus, libc::WNOHANG) };
            if dead == pid || dead < 0 {
                exited = true;
                if dead == pid {
                    if libc::WIFSIGNALED(wstatus) {
                        exit_code = 128 + libc::WTERMSIG(wstatus);
                    } else if libc::WIFEXITED(wstatus) {
                        exit_code = libc::WEXITSTATUS(wstatus);
                    }
                }
            }
        }

        // Opportunistic non-blocking drain before polling.
        if stdout_open && !to_stdout.borrow().is_empty() {
            if !drain_nonblocking_fd(libc::STDOUT_FILENO, &mut to_stdout.borrow_mut()) {
                stdout_open = false;
                to_stdout.borrow_mut().clear();
            }
        }
        if !master_eof && !to_master.is_empty() {
            if !drain_nonblocking_fd(master, &mut to_master) {
                stdin_open = false;
                to_master.clear();
            }
        }

        if master_eof && to_stdout.borrow().is_empty() {
            break;
        }

        let stdout_queued = to_stdout.borrow().len();
        let mut master_events: libc::c_short = 0;
        if !master_eof && stdout_queued < MAX_QUEUE_BYTES {
            master_events |= libc::POLLIN;
        }
        if !master_eof && !to_master.is_empty() {
            master_events |= libc::POLLOUT;
        }
        let stdout_events: libc::c_short = if stdout_open && stdout_queued > 0 {
            libc::POLLOUT
        } else {
            0
        };
        let stdin_events: libc::c_short = if stdin_open && !master_eof && to_master.len() < MAX_QUEUE_BYTES {
            libc::POLLIN
        } else {
            0
        };

        let mut fds = [
            libc::pollfd {
                fd: master,
                events: master_events,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDOUT_FILENO,
                events: stdout_events,
                revents: 0,
            },
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: stdin_events,
                revents: 0,
            },
        ];
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, POLL_TIMEOUT_MS) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            if exited && (master_eof || to_stdout.borrow().is_empty()) {
                if master_eof {
                    break;
                }
            }
            continue;
        }

        if (fds[1].revents & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP)) != 0 && stdout_open {
            if !drain_nonblocking_fd(libc::STDOUT_FILENO, &mut to_stdout.borrow_mut()) {
                stdout_open = false;
                to_stdout.borrow_mut().clear();
            }
        }
        if (fds[0].revents & libc::POLLOUT) != 0 && !master_eof && !to_master.is_empty() {
            if !drain_nonblocking_fd(master, &mut to_master) {
                stdin_open = false;
                to_master.clear();
            }
        }
        if !master_eof && (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            loop {
                if to_stdout.borrow().len() >= MAX_QUEUE_BYTES {
                    break;
                }
                let n = unsafe { libc::read(master, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let count = usize::try_from(n).unwrap_or(0);
                    parser.feed(&buf[..count]);
                    if stdout_open && !to_stdout.borrow().is_empty() {
                        if !drain_nonblocking_fd(libc::STDOUT_FILENO, &mut to_stdout.borrow_mut()) {
                            stdout_open = false;
                            to_stdout.borrow_mut().clear();
                        }
                    }
                    continue;
                }
                if n == 0 {
                    master_eof = true;
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                // Linux returns EIO on PTY master once the slave side has closed.
                master_eof = true;
                break;
            }
        }
        if stdin_open && !master_eof && (fds[2].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            loop {
                if to_master.len() >= MAX_QUEUE_BYTES {
                    break;
                }
                let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
                if n > 0 {
                    let count = usize::try_from(n).unwrap_or(0);
                    to_master.extend(&buf[..count]);
                    if !drain_nonblocking_fd(master, &mut to_master) {
                        stdin_open = false;
                        to_master.clear();
                        break;
                    }
                    continue;
                }
                if n == 0 {
                    stdin_open = false;
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    break;
                }
                stdin_open = false;
                break;
            }
        }
    }

    parser.flush();
    restore_fd_flags(libc::STDIN_FILENO, saved_stdin_flags);
    restore_fd_flags(libc::STDOUT_FILENO, saved_stdout_flags);
    if stdout_open {
        let mut q = to_stdout.borrow_mut();
        if !q.is_empty() {
            let slice = q.make_contiguous();
            let _ = write_all_fd(libc::STDOUT_FILENO, slice);
            q.clear();
        }
    }
    restore_termios(libc::STDIN_FILENO, &saved_attrs);
    unsafe {
        libc::close(master);
    }

    if !exited {
        let mut wstatus: libc::c_int = 0;
        let dead = unsafe { libc::waitpid(pid, &mut wstatus, 0) };
        if dead == pid {
            if libc::WIFSIGNALED(wstatus) {
                exit_code = 128 + libc::WTERMSIG(wstatus);
            } else if libc::WIFEXITED(wstatus) {
                exit_code = libc::WEXITSTATUS(wstatus);
            }
        }
    }
    log_event("child-exited", &exit_code.to_string());

    if let Ok(mut q) = pending.lock() {
        let mut flags: Vec<Arc<AtomicBool>> = Vec::new();
        while flags.len() < 3 {
            if let Some(f) = q.pop_back() {
                flags.push(f);
            } else {
                break;
            }
        }
        drop(q);
        // Bounded grace period for in-flight clipboard pushes (never hang exit).
        let grace_deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < grace_deadline && flags.iter().any(|f| !f.load(Ordering::Acquire)) {
            thread::sleep(Duration::from_millis(5));
        }
    }

    std::process::exit(exit_code);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tapper_extracts_bel_and_st_across_1_byte_splits() {
        let mut passthrough = Vec::new();
        let mut payloads = Vec::new();
        let stream = b"hello \x1b]52;c;aGVsbG8=\x07 mid \x1b]52;p;d29ybGQ=\x1b\\ tail\x1b[0m";
        let mut tapper = Osc52Tapper::new(
            |chunk| passthrough.extend_from_slice(chunk),
            |p| payloads.push(p),
        );
        for b in stream {
            tapper.feed(std::slice::from_ref(b));
        }
        tapper.flush();
        assert_eq!(passthrough, b"hello  mid  tail\x1b[0m");
        assert_eq!(payloads, vec![b"aGVsbG8=".to_vec(), b"d29ybGQ=".to_vec()]);
        assert_eq!(
            decode_osc52_payload(&payloads[0]).ok().as_deref(),
            Some("hello")
        );
        assert_eq!(
            decode_osc52_payload(&payloads[1]).ok().as_deref(),
            Some("world")
        );
    }

    #[test]
    fn tapper_never_holds_back_non_prefix_escape_sequences() {
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        let mut tapper = Osc52Tapper::new(|chunk| chunks.push(chunk.to_vec()), |_| {});
        tapper.feed(b"\x1b[32mgreen\x1b[0m");
        assert_eq!(chunks.concat(), b"\x1b[32mgreen\x1b[0m");
    }

    #[test]
    fn tapper_fast_path_plain_text() {
        let mut out = Vec::new();
        let mut tapper = Osc52Tapper::new(|c| out.extend_from_slice(c), |_| {});
        tapper.feed(b"plain utf8 output without escapes");
        assert_eq!(out, b"plain utf8 output without escapes");
    }

    #[test]
    fn partial_prefix_only_matches_strict_prefix() {
        assert_eq!(partial_prefix_length(b"abc\x1b", PREFIX), 1);
        assert_eq!(partial_prefix_length(b"abc\x1b]", PREFIX), 2);
        assert_eq!(partial_prefix_length(b"abc\x1b]52", PREFIX), 4);
        assert_eq!(partial_prefix_length(b"abc\x1b[0m", PREFIX), 0);
    }

    #[test]
    fn nonblocking_drain_handles_partial_writes_and_backpressure() {
        let mut fds = [-1i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let rd = fds[0];
        let wr = fds[1];
        let orig_wr = set_nonblocking(wr);
        let orig_rd = set_nonblocking(rd);
        assert!(orig_wr.is_some() && orig_rd.is_some());

        // 512 KiB exceeds Linux's 64 KiB default pipe buffer, forcing EAGAIN partial writes.
        let expected: Vec<u8> = (0..(512 * 1024)).map(|i| (i % 251) as u8).collect();
        let mut queue: VecDeque<u8> = expected.iter().copied().collect();
        let mut received: Vec<u8> = Vec::with_capacity(expected.len());
        let mut tmp = [0u8; 8192];

        let mut had_partial = false;
        while !queue.is_empty() || received.len() < expected.len() {
            if !queue.is_empty() {
                assert!(drain_nonblocking_fd(wr, &mut queue));
                if !queue.is_empty() {
                    had_partial = true;
                }
            }
            loop {
                let n = unsafe { libc::read(rd, tmp.as_mut_ptr().cast(), tmp.len()) };
                if n > 0 {
                    received.extend_from_slice(&tmp[..(n as usize)]);
                } else {
                    break;
                }
            }
        }

        restore_fd_flags(wr, orig_wr);
        restore_fd_flags(rd, orig_rd);
        unsafe {
            libc::close(rd);
            libc::close(wr);
        }
        assert!(had_partial, "expected pipe backpressure to exercise EAGAIN partial drain");
        assert_eq!(received, expected);
    }
}
