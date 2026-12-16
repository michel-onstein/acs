//! The per-session master (DESIGN §4.2, §4.5, §5.2): owns the pty and the
//! child, keeps the output ring, and serves one active client at a time over
//! a unix socket. Started by the proxy with [`spawn`]; runs `acs _master`.

use std::ffi::OsString;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use crate::outq::OutQueue;
use crate::proto::{self, err, AttachKind, Decoder, Hello, Mode, Msg, StatusInfo, WinSize};
use crate::reconnect::{Health, Liveness};
use crate::resume::{InputDedupe, OutputRing, Read, DEFAULT_RING};
use crate::session::{self, SocketDir};
use crate::sys;

/// Grace between SIGHUP and SIGKILL when a session is killed.
const KILL_GRACE: Duration = Duration::from_secs(3);
/// How often the socket path is checked (tmpfiles may remove it). A
/// master starting for this name prods the old one at once (acs-lbba), so
/// this is the backstop for a cleaner that took the `.master` file too.
/// `ACS_MASTER_REBIND_MS` changes it for tests.
fn rebind_every() -> Duration {
    sys::env_ms("ACS_MASTER_REBIND_MS", 5_000)
}
/// How often the socket and the `.master` file get their times refreshed,
/// so an age-based cleaner never sees them as old (acs-lbba).
const TOUCH_EVERY: Duration = Duration::from_secs(3600);
/// How long a new connection may take to send its first whole message
/// (HELLO, STATUS or KILL) before it is dropped (acs-3anc).
/// `ACS_MASTER_HELLO_MS` shortens it for tests.
fn hello_within() -> Duration {
    sys::env_ms("ACS_MASTER_HELLO_MS", 10_000)
}
/// How long a master waits for a client to create its session before it
/// gives up. `ACS_MASTER_ORPHAN_MS` shortens it for tests.
fn orphan_after() -> Duration {
    sys::env_ms("ACS_MASTER_ORPHAN_MS", 30_000)
}
/// How long a command on pipes that has ended waits, with nobody attached,
/// for its client to come back for the rest (DESIGN §5.5, decision 22): a
/// week, which outlasts a laptop asleep over a weekend.
/// `ACS_PIPE_UNCLAIMED_MS` changes it.
fn unclaimed_after() -> Duration {
    sys::env_ms("ACS_PIPE_UNCLAIMED_MS", 7 * 24 * 3600 * 1000)
}
/// Stop filling a client's buffer beyond this; the rest waits in the ring.
const OUT_HIGH_WATER: usize = 64 * 1024;
/// Stop reading a client's input while this much is waiting for the pty.
const PTY_IN_HIGH_WATER: usize = 1 << 20;

// ---- logging (debug aid: ACS_MASTER_LOG=<file>) -----------------------------

fn log(msg: std::fmt::Arguments<'_>) {
    if let Some(path) = std::env::var_os("ACS_MASTER_LOG") {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let _ = writeln!(f, "[{}] {}", sys::getpid(), msg);
        }
    }
}

macro_rules! mlog {
    ($($t:tt)*) => { log(format_args!($($t)*)) };
}

// ---- starting a master -----------------------------------------------------

/// Start a detached master for `session` in `dir` and wait until its socket
/// is bound. `exe` is the acs binary to run (normally `sys::self_exe()`).
pub fn spawn(exe: &Path, dir: &Path, session: &str) -> io::Result<()> {
    spawn_with_env(exe, dir, session, &[])
}

/// [`spawn`] with extra environment for the master (tests: `ACS_RING`,
/// `ACS_MASTER_REBIND_MS`, `ACS_MASTER_LOG`).
pub fn spawn_with_env(
    exe: &Path,
    dir: &Path,
    session: &str,
    env: &[(&str, &str)],
) -> io::Result<()> {
    let (r, w) = sys::pipe()?;
    let wfd = w.as_raw_fd();
    let mut cmd = Command::new(exe);
    cmd.arg("_master")
        .arg("--dir")
        .arg(dir)
        .arg("--session")
        .arg(session)
        .arg("--ready-fd")
        .arg("3")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if wfd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            } else if libc::dup2(wfd, 3) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn()?;
    drop(w);
    // The direct child forks the real master and exits at once.
    child.wait()?;
    let mut msg = Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = sys::read(r.as_raw_fd(), &mut buf)?;
        if n == 0 {
            break;
        }
        msg.extend_from_slice(&buf[..n]);
    }
    ready_reply(&String::from_utf8_lossy(&msg))
}

/// The status token a starting master writes on the ready pipe when another
/// master already holds the name (DESIGN §4.2, acs-2mfo).
const READY_BUSY: &str = "busy";

/// What a master wrote on the ready pipe, as [`spawn`]'s result: `ok`;
/// `busy: <why>` — another master won the race, `ErrorKind::AlreadyExists`,
/// so the caller connects to that one instead; `err: <why>` — it failed.
///
/// An `err:` that says "already has a master" is a master from before the
/// `busy` token (acs 0.23.0 and earlier), which an upgrade can still leave a proxy
/// talking to; its text is frozen, so matching it is safe where matching a
/// current master's wording was not.
fn ready_reply(msg: &str) -> io::Result<()> {
    let msg = msg.trim();
    if msg == "ok" {
        return Ok(());
    }
    if msg.is_empty() {
        return Err(io::Error::other("master exited before it was ready"));
    }
    if let Some(why) = msg
        .strip_prefix(READY_BUSY)
        .and_then(|r| r.strip_prefix(':'))
    {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, why.trim()));
    }
    let why = msg.strip_prefix("err:").map_or(msg, str::trim);
    if why.contains("already has a master") {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, why));
    }
    Err(io::Error::other(why.to_string()))
}

// ---- `acs _master` ---------------------------------------------------------

struct Args {
    dir: PathBuf,
    session: String,
    ready_fd: Option<RawFd>,
    ring: usize,
}

fn parse_args(args: &[OsString]) -> Result<Args, String> {
    let mut dir = None;
    let mut session = None;
    let mut ready_fd = None;
    // Output history kept for resume (DESIGN §4.2); `ACS_RING` in bytes.
    let mut ring = sys::env_or("ACS_RING", DEFAULT_RING);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .and_then(|v| v.to_str())
                .map(str::to_string)
                .ok_or_else(|| format!("{} needs a value", a.to_string_lossy()))
        };
        match a.to_str() {
            // Absolute before the daemon's chdir to `/` (acs-7nan).
            Some("--dir") => {
                let d = PathBuf::from(val()?);
                dir = Some(std::path::absolute(&d).unwrap_or(d));
            }
            Some("--session") => session = Some(val()?),
            Some("--ready-fd") => ready_fd = Some(val()?.parse().map_err(|_| "bad --ready-fd")?),
            Some("--ring") => ring = val()?.parse().map_err(|_| "bad --ring")?,
            _ => return Err(format!("unexpected argument {}", a.to_string_lossy())),
        }
    }
    let session = session.ok_or("missing --session")?;
    session::validate_name(&session)?;
    Ok(Args {
        dir: dir.unwrap_or_else(SocketDir::default_path),
        session,
        ready_fd,
        ring: ring.max(4096),
    })
}

fn report(fd: Option<RawFd>, msg: &str) {
    if let Some(fd) = fd {
        let _ = sys::write_all(fd, msg.as_bytes());
        // SAFETY: we own the inherited descriptor and close it once.
        unsafe { libc::close(fd) };
    }
}

/// Entry point of `acs _master` (arguments after the role).
pub fn main(args: &[OsString]) -> ExitCode {
    let args = match parse_args(args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("acs _master: {e}");
            return ExitCode::from(2);
        }
    };
    sys::close_inherited(&args.ready_fd.into_iter().collect::<Vec<_>>());
    // Detach: the proxy waits for this process, the grandchild is the master.
    // SAFETY: single-threaded at this point; the parent only calls _exit.
    match unsafe { libc::fork() } {
        -1 => {
            report(
                args.ready_fd,
                &format!("err: fork: {}\n", io::Error::last_os_error()),
            );
            return ExitCode::from(1);
        }
        0 => {}
        _ => unsafe { libc::_exit(0) },
    }
    // SAFETY: setsid in the new child cannot fail meaningfully here.
    unsafe { libc::setsid() };
    let _ = std::env::set_current_dir("/");
    let _ = sys::signals::ignore(libc::SIGPIPE);
    let _ = sys::signals::ignore(libc::SIGHUP);
    let _ = sys::signals::ignore(libc::SIGTTOU);
    let _ = sys::signals::ignore(libc::SIGTTIN);

    let master = match Master::bind(&args) {
        Ok(m) => m,
        // The text after the token keeps "already has a master": a proxy
        // from before the token matches on it (acs-2mfo).
        Err(BindErr::Busy(e)) => {
            mlog!("not starting: {e}");
            report(args.ready_fd, &format!("{READY_BUSY}: {e}\n"));
            return ExitCode::from(1);
        }
        Err(BindErr::Failed(e)) => {
            mlog!("bind failed: {e}");
            report(args.ready_fd, &format!("err: {e}\n"));
            return ExitCode::from(1);
        }
    };
    report(args.ready_fd, "ok\n");
    mlog!("master for '{}' ready", args.session);
    match master.run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            mlog!("master failed: {e}");
            ExitCode::from(1)
        }
    }
}

// ---- the master proper -----------------------------------------------------

#[derive(PartialEq, Eq)]
enum ConnState {
    /// Waiting for HELLO or STATUS.
    Pending,
    /// The one attached client; `next` is the next output offset to send.
    Active { next: u64 },
    /// Flush what is queued, then close.
    Closing,
    /// Asked to end the session from outside it (an authorized KILL before
    /// any HELLO): held open, and deaf, until the master exits, so the
    /// asker sees when the session is gone.
    Ending,
}

/// Whether two identities are the same person, for the purpose of taking a
/// session over without asking (acs-ovq).
///
/// An empty identity is *unknown*, not a name, so it matches nothing — not
/// even another empty one. It used to short-circuit the comparison, which
/// meant a client that simply sent no identity disabled the question for
/// everybody: while it was attached, anyone took the session silently, and
/// `acs list` showed a dash where a name belongs. The one thing DESIGN §4.5
/// asks of this mechanism is that nobody takes someone else's session by
/// accident, and that did not survive leaving a variable unset.
fn same_person(a: &str, b: &str) -> bool {
    !a.is_empty() && a == b
}

/// An identity as it may be stored and shown: it is asserted by the client
/// and never checked, so it is held to a length and stripped of anything
/// that could steer a terminal (acs-ovq, acs-w1z).
fn clean_identity(identity: &str) -> String {
    crate::safe::display_max(identity.trim(), 128)
}

struct Conn {
    stream: UnixStream,
    dec: Decoder,
    out: OutQueue,
    state: ConnState,
    identity: String,
    since: u64,
    dead: bool,
    /// Pings the attached client after silence and gives it up when it
    /// stays silent (DESIGN §5.3, acs-ode).
    live: Liveness,
    /// How many of our PINGs this connection has answered. It restarts
    /// with the connection, so the debug log says how many liveness rounds
    /// *one* link survived rather than how many went by (acs-o6x).
    answered: u64,
    /// Until the first whole message arrives: when the connection is given
    /// up. Without it a connection that never says anything — a stuck or
    /// hostile process of this uid — stayed Pending for good, and since
    /// the "nobody is coming" exit waits for no connections, it kept a
    /// childless master (and its line in `acs list`) alive indefinitely
    /// (acs-3anc). Cleared by the first message, so a client answered BUSY
    /// may take its time deciding whether to take over.
    first_by: Option<Instant>,
    /// A command on pipes has ended and this connection was sent its
    /// EXIT (DESIGN §5.5).
    exited: bool,
}

impl Conn {
    fn send(&mut self, m: &Msg) {
        m.encode(self.out.tail());
    }

    /// Write as much queued output as the socket takes.
    fn flush(&mut self) {
        if !self.dead && !self.out.flush(self.stream.as_raw_fd()) {
            self.dead = true;
        }
    }
}

struct Child {
    pid: i32,
    /// The pty, or on pipes the command's stdin, `None` once that is
    /// closed (DESIGN §5.5).
    pty: Option<OwnedFd>,
    command: String,
    status: Option<i32>,
    /// Output may still come: the pty, or on pipes either of `outs`.
    pty_open: bool,
    /// On pipes, the command's stdout and stderr, each with its record
    /// tag; a stream is dropped at its end of file.
    outs: Vec<(u8, OwnedFd)>,
}

impl Child {
    fn fd(&self) -> RawFd {
        self.pty.as_ref().map_or(-1, |f| f.as_raw_fd())
    }
}

struct Master {
    session: String,
    sock_path: PathBuf,
    listener: UnixListener,
    sock_ino: (u64, u64),
    signals: OwnedFd,
    conns: Vec<Conn>,
    child: Option<Child>,
    ring: OutputRing,
    input: InputDedupe,
    pty_in: Vec<u8>,
    /// Input sequence last ACKed to the attached client.
    acked: u64,
    instance: u64,
    created_at: u64,
    creator: String,
    last_identity: String,
    size: WinSize,
    /// When someone last typed into the session (since it started): what
    /// `acs list` shows as IDLE. Only keyboard input counts — not the
    /// command's output, which a TUI such as an agent's never stops
    /// redrawing, and not an attach — so a detached session reads as
    /// unattended rather than in use.
    last_input: Instant,
    kill_deadline: Option<Instant>,
    next_rebind: Instant,
    next_touch: Instant,
    /// `<dir>/<session>.master`, see [`MasterFile`].
    master_path: PathBuf,
    master_file: Option<MasterFile>,
    /// The command runs on pipes, not a pty (DESIGN §5.5).
    pipe: bool,
    /// On pipes, the output offset the client has written out: the ring
    /// never overwrites past it, attached or not.
    out_acked: u64,
    /// On pipes, where the client's input ended: stdin is closed once
    /// everything before it is written.
    eof_at: Option<u64>,
    /// Asked to end the session: on pipes too, it ends with the child, as
    /// a session on a pty does, without waiting for a DETACH.
    ending: bool,
    /// On pipes, once the command has ended and nobody is attached: when
    /// the master stops waiting for its client (acs-f1sp).
    unclaimed_by: Option<Instant>,
}

/// `<dir>/<session>.master`, flocked by the live master for as long as it
/// serves the session, with its pid inside (acs-lbba). A cleaner may delete
/// the socket under a live master; a master starting for the same name then
/// finds this lock held, prods the holder with `SIGUSR1` to re-bind at once,
/// and steps aside — instead of starting a second shell beside the first,
/// which would leave the old one running unreachable for good.
struct MasterFile {
    _lock: sys::Flock,
    ino: (u64, u64),
}

impl MasterFile {
    /// Take the lock and write our pid; `Ok(None)` while another master
    /// holds it.
    fn take(path: &Path) -> io::Result<Option<MasterFile>> {
        let Some(lock) = sys::Flock::try_lock(path)? else {
            return Ok(None);
        };
        // SAFETY: plain syscalls on a descriptor we own.
        if unsafe { libc::ftruncate(lock.fd(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        sys::write_all(lock.fd(), format!("{}\n", sys::getpid()).as_bytes())?;
        let m = std::fs::metadata(path)?;
        Ok(Some(MasterFile {
            _lock: lock,
            ino: (m.dev(), m.ino()),
        }))
    }

    /// Ask the master holding `path` to re-bind its socket now.
    fn prod_holder(path: &Path) {
        let pid = std::fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok());
        // Never 0 or -1: those would signal a group, or everything we own.
        match pid.filter(|&p| p > 1) {
            Some(p) => {
                mlog!("socket gone under live master {p}: asking it to re-bind");
                let _ = sys::kill(p, libc::SIGUSR1);
            }
            None => mlog!("{} is locked but names no pid", path.display()),
        }
    }
}

/// The pty's foreground process group, if it is one we may signal
/// (`sys::valid_pgrp`: never 0, which a pty without one reports).
fn fg_pgrp(pty: RawFd) -> Option<i32> {
    sys::tcgetpgrp(pty)
        .ok()
        .and_then(|p| sys::valid_pgrp(p, sys::getpgrp()))
}

/// After the child's exit status is known: whether the pty has nothing
/// more to read. Only a poll that runs its full course afterwards can say
/// so — the poll that saw the status may have been cut short by SIGCHLD, or
/// have returned for another descriptor, while the child's last output was
/// still on its way to the master side (acs-u3c).
fn pty_drained(fd: RawFd) -> bool {
    let mut p = [sys::pollfd(fd, libc::POLLIN)];
    match sys::poll_retry(&mut p, 50) {
        Ok(_) => p[0].revents & libc::POLLIN == 0,
        Err(_) => true,
    }
}

fn bind(path: &Path) -> io::Result<(UnixListener, (u64, u64))> {
    // The socket used to land at 0777 masked by whatever umask the master
    // inherited, and nothing narrowed it afterwards: the 0700 directory and
    // the peer-uid check on every accept were the only controls. Both hold,
    // so this is depth rather than a hole — but a permissive umask should
    // not leave the peer check standing on its own (acs-hjk).
    //
    // Created 0600 rather than chmod'd to it: there is then no instant when
    // it is anything else, and macOS refuses `fchmod` on a socket anyway.
    let l = {
        let _mask = sys::Umask::set(0o177);
        UnixListener::bind(path)?
    };
    l.set_nonblocking(true)?;
    let m = std::fs::metadata(path)?;
    Ok((l, (m.dev(), m.ino())))
}

/// Why [`Master::bind`] did not bind.
enum BindErr {
    /// Another master holds the name: the race was lost, not a failure.
    Busy(String),
    Failed(String),
}

impl From<String> for BindErr {
    fn from(e: String) -> Self {
        BindErr::Failed(e)
    }
}

impl Master {
    fn bind(args: &Args) -> Result<Master, BindErr> {
        let dir = SocketDir::open_at(args.dir.clone()).map_err(|e| e.to_string())?;
        let sock_path = dir.socket_path(&args.session)?;
        // Check and bind atomically against other masters of this name.
        let _lock = dir.create_lock(&args.session).map_err(|e| e.to_string())?;
        // A stale socket (nobody listening) is replaced; a live one means
        // another master won the race.
        if UnixStream::connect(&sock_path).is_ok() {
            return Err(BindErr::Busy(format!(
                "session '{}' already has a master",
                args.session
            )));
        }
        // No socket answers, but the master may still be alive: a cleaner
        // can delete the socket under it. Then it re-binds, not us.
        let master_path = dir.master_path(&args.session)?;
        let master_file = match MasterFile::take(&master_path) {
            Ok(Some(f)) => f,
            Ok(None) => {
                MasterFile::prod_holder(&master_path);
                return Err(BindErr::Busy(format!(
                    "session '{}' already has a master",
                    args.session
                )));
            }
            Err(e) => return Err(format!("lock {}: {e}", master_path.display()).into()),
        };
        let _ = std::fs::remove_file(&sock_path);
        let (listener, sock_ino) =
            bind(&sock_path).map_err(|e| format!("bind {}: {e}", sock_path.display()))?;
        let signals =
            sys::signals::install(&[libc::SIGCHLD, libc::SIGTERM, libc::SIGINT, libc::SIGUSR1])
                .map_err(|e| e.to_string())?;
        Ok(Master {
            session: args.session.clone(),
            sock_path,
            listener,
            sock_ino,
            signals,
            conns: Vec::new(),
            child: None,
            ring: OutputRing::new(args.ring),
            input: InputDedupe::default(),
            pty_in: Vec::new(),
            acked: 0,
            instance: sys::random_u64(),
            created_at: sys::unix_now(),
            creator: String::new(),
            last_identity: String::new(),
            size: WinSize::default(),
            last_input: Instant::now(),
            kill_deadline: None,
            next_rebind: Instant::now() + rebind_every(),
            next_touch: Instant::now() + TOUCH_EVERY,
            master_path,
            master_file: Some(master_file),
            pipe: false,
            out_acked: 0,
            eof_at: None,
            ending: false,
            unclaimed_by: None,
        })
    }

    fn active(&self) -> Option<usize> {
        self.conns
            .iter()
            .position(|c| matches!(c.state, ConnState::Active { .. }) && !c.dead)
    }

    /// How much more the ring takes before it overwrites what the active
    /// client has not been sent; unbounded with no active client.
    fn ring_room(&self) -> usize {
        // Once asked to end, nobody waits for the rest: let it drain.
        if self.pipe && !self.ending {
            return self.ring.room_before_overwrite(self.out_acked);
        }
        match self.active().map(|i| &self.conns[i].state) {
            Some(ConnState::Active { next }) => self.ring.room_before_overwrite(*next),
            _ => usize::MAX,
        }
    }

    fn run(mut self) -> io::Result<()> {
        let mut buf = vec![0u8; 64 * 1024];
        // Without a child after a while nobody is coming: give up.
        let give_up = Instant::now() + orphan_after();
        loop {
            // A connection that has said nothing in time is dropped, so it
            // cannot hold off the exit below (acs-3anc).
            let now = Instant::now();
            for c in &mut self.conns {
                if c.state == ConnState::Pending && c.first_by.is_some_and(|d| now >= d) {
                    mlog!("a connection sent nothing in time: dropping it");
                    c.dead = true;
                }
            }
            self.conns.retain(|c| !c.dead);
            if self.child.is_none() && self.conns.is_empty() && now >= give_up {
                mlog!("no client ever created the session; exiting");
                self.cleanup();
                return Ok(());
            }
            if let Some(ch) = &self.child {
                if ch.status.is_some() && !ch.pty_open && (!self.pipe || self.ending) {
                    return self.finish();
                }
            }

            // Refill and flush before deciding what to wait for: a flush that
            // empties the client's buffer must be followed by a refill from
            // the ring, or with the ring full (no pty POLLIN) and the buffer
            // empty (no POLLOUT) nothing would ever wake us.
            self.pump_output(OUT_HIGH_WATER);
            for c in &mut self.conns {
                c.flush();
            }
            self.pump_output(OUT_HIGH_WATER);
            // On pipes the session ends when its client has the end: EXIT
            // once all output is sent, then a DETACH says it arrived
            // (DESIGN §5.5).
            if let Some(Child {
                status: Some(status),
                pty_open: false,
                ..
            }) = &self.child
            {
                let done = ConnState::Active {
                    next: self.ring.end(),
                };
                for c in &mut self.conns {
                    if c.state == done && !c.exited {
                        c.exited = true;
                        c.send(&Msg::Exit { status: *status });
                    }
                }
            }

            // Ping the attached client after silence, and give up one that
            // stays silent: a client that vanished without closing (a laptop
            // powered off, no FIN reaching the host) would otherwise hold
            // the pty back for good once the ring is full (acs-ode).
            //
            // Not while its socket is masked for the pty's high water,
            // though: we are not reading it, so its silence is ours
            // (acs-009c).
            let mut wake = u64::MAX;
            let deaf = self.pty_in.len() >= PTY_IN_HIGH_WATER;
            for c in &mut self.conns {
                if !matches!(c.state, ConnState::Active { .. }) || c.dead {
                    continue;
                }
                if deaf {
                    c.live.not_listening();
                }
                match c.live.tick(c.out.tail()) {
                    Health::Dead => {
                        mlog!("the client stopped answering: dropping it");
                        c.dead = true;
                    }
                    Health::Ok => wake = wake.min(c.live.next_deadline_ms()),
                }
            }
            self.conns.retain(|c| !c.dead);
            // A command on pipes that has ended waits for its client only
            // so long with nobody attached: one killed or gone for good
            // would otherwise leave it, ring and all, until someone ends it
            // from the menu (DESIGN §5.5, acs-f1sp).
            let ended = self.pipe
                && self
                    .child
                    .as_ref()
                    .is_some_and(|c| c.status.is_some() && !c.pty_open);
            if !ended || self.active().is_some() {
                self.unclaimed_by = None;
            } else if *self
                .unclaimed_by
                .get_or_insert_with(|| Instant::now() + unclaimed_after())
                <= Instant::now()
            {
                mlog!("nobody came back for the command's end; exiting");
                return self.finish();
            }

            let mut fds = vec![
                sys::pollfd(self.listener.as_raw_fd(), libc::POLLIN),
                sys::pollfd(self.signals.as_raw_fd(), libc::POLLIN),
            ];
            let pty_idx = fds.len();
            let mut pty_events = 0;
            let room = self.ring_room();
            if let Some(ch) = &self.child {
                if ch.pty_open || self.pipe {
                    if room > 0 && !self.pipe {
                        pty_events |= libc::POLLIN;
                    }
                    if !self.pty_in.is_empty() {
                        pty_events |= libc::POLLOUT;
                    }
                }
                fds.push(sys::wait_for(ch.fd(), pty_events));
                for (_, f) in &ch.outs {
                    let ev = if room > 3 { libc::POLLIN } else { 0 };
                    fds.push(sys::wait_for(f.as_raw_fd(), ev));
                }
            }
            let conn_base = fds.len();
            for c in &self.conns {
                let mut ev = 0;
                // Masked past the high water (acs-009c: liveness above
                // excuses the silence this causes).
                if self.pty_in.len() < PTY_IN_HIGH_WATER && c.state != ConnState::Closing {
                    ev |= libc::POLLIN;
                }
                if !c.out.is_empty() {
                    ev |= libc::POLLOUT;
                }
                fds.push(sys::pollfd(c.stream.as_raw_fd(), ev));
            }

            let now = Instant::now();
            let mut timeout = self.next_rebind.saturating_duration_since(now);
            for d in [self.kill_deadline, self.unclaimed_by]
                .into_iter()
                .flatten()
            {
                timeout = timeout.min(d.saturating_duration_since(now));
            }
            for c in &self.conns {
                if let Some(d) = c.first_by {
                    timeout = timeout.min(d.saturating_duration_since(now));
                }
            }
            // Wake for the "nobody is coming" exit too: the rebind check
            // alone would leave it to the next minute.
            if self.child.is_none() {
                timeout = timeout.min(give_up.saturating_duration_since(now));
            }
            if wake != u64::MAX {
                let ms = wake.saturating_sub(sys::now_ms());
                timeout = timeout.min(Duration::from_millis(ms));
            }
            // While the child is gone but the pty still drains, poll quickly.
            if self
                .child
                .as_ref()
                .is_some_and(|c| c.status.is_some() && c.pty_open)
            {
                timeout = timeout.min(Duration::from_millis(50));
            }
            sys::poll(&mut fds, sys::poll_timeout(timeout))?;

            if fds[1].revents != 0 {
                for sig in sys::signals::drain(self.signals.as_raw_fd()) {
                    match sig {
                        libc::SIGCHLD => self.reap(),
                        // A master starting for our name found the socket
                        // gone: re-bind it now (acs-lbba).
                        libc::SIGUSR1 => self.next_rebind = Instant::now(),
                        _ => {
                            mlog!("signal {sig}: killing session");
                            self.start_kill();
                        }
                    }
                }
            }
            self.reap();
            if self.kill_deadline.is_some_and(|d| Instant::now() >= d) {
                self.hard_kill();
            }
            if Instant::now() >= self.next_rebind {
                self.check_socket();
            }
            if fds[0].revents != 0 {
                self.accept();
            }

            if self.child.is_some() && pty_idx < fds.len() && conn_base > pty_idx {
                let re = fds[pty_idx].revents;
                // On pipes an error is the reader gone: the write says so.
                if re & libc::POLLOUT != 0 || (self.pipe && re != 0) {
                    self.write_pty();
                }
                if self.pipe {
                    self.read_outs(&fds[pty_idx + 1..conn_base], &mut buf);
                } else if re & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    self.read_pty(&mut buf);
                }
                // A dead child and nothing more to read although we asked:
                // the output is complete (a background job may still hold
                // the pty open, but the session is over) — once a quiet
                // poll after the exit confirms it.
                if let Some(ch) = &mut self.child {
                    let asked = pty_events & libc::POLLIN != 0;
                    if ch.status.is_some()
                        && ch.pty_open
                        && asked
                        && re & libc::POLLIN == 0
                        && pty_drained(ch.fd())
                    {
                        ch.pty_open = false;
                    }
                }
            }

            for i in 0..self.conns.len() {
                let re = fds.get(conn_base + i).map(|f| f.revents).unwrap_or(0);
                if re & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                    self.read_conn(i, &mut buf);
                }
            }
            self.pump_output(OUT_HIGH_WATER);
            for c in &mut self.conns {
                c.flush();
                if c.state == ConnState::Closing && c.out.is_empty() {
                    c.dead = true;
                }
            }
            self.conns.retain(|c| !c.dead);
            if !self.pty_in.is_empty() || self.pipe {
                self.write_pty();
            }
            self.ack_written();
            for c in &mut self.conns {
                c.flush();
            }
        }
    }

    fn accept(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    match sys::peer_uid(stream.as_raw_fd()) {
                        Ok(uid) if uid == sys::getuid() => {}
                        other => {
                            mlog!("refusing connection from uid {other:?}");
                            continue;
                        }
                    }
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    self.conns.push(Conn {
                        stream,
                        dec: Decoder::new(),
                        out: OutQueue::default(),
                        state: ConnState::Pending,
                        identity: String::new(),
                        since: 0,
                        dead: false,
                        live: Liveness::new(),
                        answered: 0,
                        first_by: Some(Instant::now() + hello_within()),
                        exited: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    mlog!("accept: {e}");
                    break;
                }
            }
        }
    }

    fn read_conn(&mut self, i: usize, buf: &mut [u8]) {
        let n = match sys::read(self.conns[i].stream.as_raw_fd(), buf) {
            Ok(0) => {
                mlog!("client closed the connection");
                self.conns[i].dead = true;
                return;
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
            Err(e) => {
                mlog!("client connection failed: {e}");
                self.conns[i].dead = true;
                return;
            }
        };
        self.conns[i].live.heard();
        if matches!(self.conns[i].state, ConnState::Closing | ConnState::Ending) {
            // Taken over, detached or refused: whatever it still sends —
            // INPUT, RESIZE, KILL — is no longer for this session (acs-d1v).
            // Reading on lets us see its end of stream.
            return;
        }
        self.conns[i].dec.push(&buf[..n]);
        loop {
            let msg = match self.conns[i].dec.next_msg() {
                Ok(Some(m)) => {
                    self.conns[i].first_by = None;
                    m
                }
                Ok(None) => break,
                Err(e) => {
                    mlog!("protocol error: {e}");
                    let c = &mut self.conns[i];
                    c.send(&Msg::Error {
                        code: err::BAD_REQUEST,
                        message: e.to_string(),
                    });
                    c.state = ConnState::Closing;
                    break;
                }
            };
            self.handle(i, msg);
            if self.conns[i].dead
                || matches!(self.conns[i].state, ConnState::Closing | ConnState::Ending)
            {
                break;
            }
        }
    }

    fn handle(&mut self, i: usize, msg: Msg) {
        let pending = self.conns[i].state == ConnState::Pending;
        match msg {
            Msg::Hello(h) if pending => self.hello(i, h),
            Msg::Status if pending => {
                let info = self.status();
                let c = &mut self.conns[i];
                c.send(&Msg::StatusReply(info));
                c.state = ConnState::Closing;
            }
            // A KILL from outside the session says who is asking, and is
            // held to the rule a takeover is held to (acs-fbo): a session
            // another identity is attached to answers BUSY unless the asker
            // has already agreed to take it from them. Before this, a five
            // byte frame from any process of this uid ended any session,
            // and a connection that had just been *refused* with BUSY could
            // destroy the very session it was denied. It does not attach on
            // the way — that would send the attached client TAKEOVER, and
            // the session is about to end, not change hands.
            Msg::Kill { identity, force } if pending => {
                let identity = clean_identity(&identity);
                if let Some(a) = self.active() {
                    let other = &self.conns[a];
                    if !force && !same_person(&other.identity, &identity) {
                        mlog!(
                            "kill from {identity} refused: {} is attached",
                            other.identity
                        );
                        let busy = Msg::Busy {
                            identity: other.identity.clone(),
                            since: other.since,
                        };
                        // Stay pending: the asker may agree and retry.
                        self.trail("kill-refused", &identity);
                        self.conns[i].send(&busy);
                        return;
                    }
                }
                mlog!("kill requested from outside the session by {identity}");
                self.trail("kill", &identity);
                self.conns[i].state = ConnState::Ending;
                self.start_kill();
            }
            _ if pending => {
                let c = &mut self.conns[i];
                c.send(&Msg::Error {
                    code: err::BAD_REQUEST,
                    message: "expected HELLO".into(),
                });
                c.state = ConnState::Closing;
            }
            // On pipes: an empty INPUT is the end of input at `seq`, and an
            // ACK is how much output the client has written out (§5.5).
            Msg::Input { seq, bytes } if self.pipe && bytes.is_empty() => self.eof_at = Some(seq),
            Msg::Ack { seq } if self.pipe => self.out_acked = self.out_acked.max(seq),
            Msg::Input { seq, bytes } => {
                // A sequence whose end does not fit in a u64 is not a
                // sequence: treat the frame as malformed (acs-hpf).
                let Some(new) = self.input.accept(seq, &bytes) else {
                    let c = &mut self.conns[i];
                    c.send(&Msg::Error {
                        code: err::BAD_REQUEST,
                        message: "input sequence out of range".into(),
                    });
                    c.state = ConnState::Closing;
                    return;
                };
                if !new.is_empty() {
                    self.pty_in.extend_from_slice(new);
                    self.last_input = Instant::now();
                }
                // No ACK here: it goes out once the bytes have reached the
                // pty, since DESIGN §5.2 lets the client forget what is
                // ACKed and a queued write can still be dropped (acs-evm).
            }
            Msg::Resize(s) => self.resize(s, false),
            Msg::Ping(n) => self.conns[i].send(&Msg::Pong(n)),
            // Our own PING answered. `read_conn` has already counted the
            // bytes as liveness; the line is what a test — and anyone
            // reading the log after a link was given up on — can see the
            // handshake by, and its number restarts with the link.
            Msg::Pong(_) => {
                self.conns[i].answered += 1;
                mlog!(
                    "the client answered ping {} on this link",
                    self.conns[i].answered
                );
            }
            // The client has the EXIT of a command on pipes: done.
            Msg::Detach if self.pipe && self.child.as_ref().is_some_and(|c| c.status.is_some()) => {
                self.cleanup();
                std::process::exit(0);
            }
            Msg::Detach => {
                mlog!("client detached");
                self.conns[i].state = ConnState::Closing;
            }
            Msg::Kill { identity, .. } => {
                mlog!("kill requested by the attached client {identity}");
                self.trail("kill", &clean_identity(&identity));
                self.start_kill();
            }
            other => mlog!("ignoring unexpected {}", other.kind()),
        }
    }

    /// Append one line to the session's trail (acs-ovq).
    ///
    /// DESIGN §4.5 declares no security boundary inside one Unix account,
    /// and that is a fair trade — but it left *no record either*. Anyone on
    /// the account could attach as somebody else, or end a session, and the
    /// only trace was an `mlog!` that writes nothing unless a debug
    /// variable happens to be set. A boundary one chooses not to draw is
    /// different from one nobody can see across, so this is written
    /// unconditionally: who asked, what they did, and the uid the kernel
    /// says they are.
    ///
    /// It lives beside the socket, in the per-uid directory that is already
    /// 0700, and is never read back by acs — the directory scan only looks
    /// at `*.sock`. Failures are ignored: a session must not end because a
    /// disk is full.
    fn trail(&self, what: &str, identity: &str) {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let path = self.sock_path.with_extension("log");
        let who = match identity.is_empty() {
            true => "-".to_string(),
            false => identity.to_string(),
        };
        let line = format!(
            "{} {what} identity={who} uid={} pid={}\n",
            sys::unix_now(),
            sys::getuid(),
            sys::getpid()
        );
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    fn hello(&mut self, i: usize, h: Hello) {
        // Asserted by the client and never checked, so bound it and strip
        // anything that could steer a terminal before it is stored, shown
        // or written to the trail (acs-ovq).
        let h = Hello {
            identity: clean_identity(&h.identity),
            ..h
        };
        let reject = |c: &mut Conn, code: u16, message: String| {
            c.send(&Msg::Error { code, message });
            c.state = ConnState::Closing;
        };
        if h.proto != proto::PROTO_VERSION {
            let msg = format!(
                "session '{}' runs acs protocol {} but the client speaks {} — finish or kill the session with the matching acs version",
                self.session,
                proto::PROTO_VERSION,
                h.proto
            );
            return reject(&mut self.conns[i], err::PROTO_MISMATCH, msg);
        }
        if h.session != self.session {
            let msg = format!("this is session '{}', not '{}'", self.session, h.session);
            return reject(&mut self.conns[i], err::BAD_REQUEST, msg);
        }
        // A command on pipes resumes only its own instance: this master is
        // a later session under a freed name (acs-f1sp), not one to attach
        // to — nor to take over from its own client.
        if h.pipe && h.resume.is_some_and(|r| r.instance != self.instance) {
            let msg = format!("no session '{}'", self.session);
            return reject(&mut self.conns[i], err::NO_SESSION, msg);
        }
        let exists = self.child.is_some();
        if exists && h.pipe != self.pipe {
            let msg = format!(
                "session '{}' {} a terminal and cannot be attached",
                self.session,
                if self.pipe { "runs without" } else { "has" }
            );
            return reject(&mut self.conns[i], err::BAD_REQUEST, msg);
        }
        match (h.mode, exists) {
            (Mode::Attach, false) => {
                let msg = format!("no session '{}'", self.session);
                return reject(&mut self.conns[i], err::NO_SESSION, msg);
            }
            (Mode::Create, true) => {
                let msg = format!("session '{}' already exists", self.session);
                return reject(&mut self.conns[i], err::EXISTS, msg);
            }
            _ => {}
        }
        if let Some(a) = self.active() {
            if a != i {
                let other = &self.conns[a];
                if !h.force && !same_person(&other.identity, &h.identity) {
                    let busy = Msg::Busy {
                        identity: other.identity.clone(),
                        since: other.since,
                    };
                    // Stay pending: the client may retry with `force`.
                    self.trail("attach-refused", &h.identity);
                    self.conns[i].send(&busy);
                    return;
                }
                mlog!("takeover by {}", h.identity);
                self.trail("takeover", &h.identity);
                let old = &mut self.conns[a];
                old.send(&Msg::Takeover);
                old.state = ConnState::Closing;
            }
        }

        let mut created = false;
        if !exists {
            if let Err(e) = self.start_child(&h) {
                let msg = format!("cannot start the session: {e}");
                return reject(&mut self.conns[i], err::INTERNAL, msg);
            }
            created = true;
            self.creator = h.identity.clone();
        }

        let (next, kind) = match h.resume {
            Some(r) if r.instance == self.instance => match self.ring.read_from(r.offset, 0) {
                Read::Data(..) => (r.offset, AttachKind::Resumed),
                Read::Gap(_) | Read::Future => (self.ring.end(), AttachKind::Gap),
            },
            _ => (self.ring.end(), AttachKind::Fresh),
        };
        // A new session starts at offset 0 so the first prompt is not lost.
        let next = if created { 0 } else { next };
        // The client has written out what it resumes from (DESIGN §5.5).
        if kind == AttachKind::Resumed {
            self.out_acked = self.out_acked.max(next);
        }

        let input_seq = self.written_to_pty();
        let c = &mut self.conns[i];
        c.identity = h.identity.clone();
        c.since = sys::unix_now();
        c.state = ConnState::Active { next };
        c.live = Liveness::new();
        c.send(&Msg::Welcome(proto::Welcome {
            proto: proto::PROTO_VERSION,
            session: self.session.clone(),
            instance: self.instance,
            offset: next,
            created,
            kind,
            input_seq,
        }));
        self.trail(if created { "create" } else { "attach" }, &h.identity);
        self.last_identity = h.identity;
        // Fresh or gap: the client cleared its screen, so force a redraw
        // even when the size did not change (dtach's -r winch).
        let redraw = !created && kind != AttachKind::Resumed;
        self.resize(h.size, redraw);
    }

    fn start_child(&mut self, h: &Hello) -> io::Result<()> {
        let pipe = h.pipe;
        let (pty, slave) = match pipe {
            // On pipes the "pty" is the command's stdin (DESIGN §5.5).
            true => sys::pipe().map(|(r, w)| (w, r))?,
            false => sys::openpty()?,
        };
        if h.size.cols > 0 && h.size.rows > 0 && !pipe {
            sys::set_winsize(slave.as_raw_fd(), &h.size)?;
            self.size = h.size;
        }
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/bin/sh".into());
        let (mut cmd, desc) = if h.command.is_empty() {
            let mut c = Command::new(&shell);
            c.arg("-l");
            (c, format!("{shell} -l"))
        } else {
            // As ssh runs a remote command (DESIGN §4.2): the words joined
            // with spaces, read by the login shell — so `acs host -- 'a | b'`
            // pipes, and `acs host -- ls *.log` globs on the host.
            let line = crate::ssh::command_line(&h.command);
            let mut c = Command::new(&shell);
            c.arg("-c").arg(&line);
            (c, line)
        };
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
        cmd.current_dir(&home)
            .env("ACS_SESSION", &self.session)
            .env_remove("ACS_SOCKET_DIR")
            .env_remove("ACS_MASTER_LOG")
            .env_remove("ACS_RING")
            .env_remove("ACS_MASTER_REBIND_MS");
        // The session outlives the ssh login that created it, and everyone
        // who attaches later inherits that login's environment (acs-aps).
        // Two problems, both invisible:
        //
        // - `SSH_AUTH_SOCK` points at the *creator's* forwarded agent. Bob
        //   attaches to a session Alice created with forwarding on, and his
        //   shell signs with Alice's keys for as long as her connection
        //   lives. Same uid, so nothing is escalated that `/proc` would not
        //   have given him — but acs hands it over without anyone asking.
        // - The rest are simply wrong for everyone but the creator:
        //   `SSH_CONNECTION` and `SSH_CLIENT` name her laptop, `DISPLAY`
        //   her screen.
        //
        // None can be kept accurate, because there is one shell and many
        // attachers over time, so none is passed on. A session is not a
        // login. Anyone who wants an agent in there can export one.
        for stale in [
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            "SSH_CONNECTION",
            "SSH_CLIENT",
            "SSH_TTY",
            "SSH_ORIGINAL_COMMAND",
            "KRB5CCNAME",
            "DISPLAY",
            "XAUTHORITY",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_SESSION_ID",
            "XDG_SESSION_TYPE",
            "XDG_SESSION_CLASS",
        ] {
            cmd.env_remove(stale);
        }
        if h.term.is_empty() {
            cmd.env("TERM", "xterm-256color");
        } else {
            cmd.env("TERM", &h.term);
        }
        if h.colorterm.is_empty() {
            cmd.env_remove("COLORTERM");
        } else {
            cmd.env("COLORTERM", &h.colorterm);
        }
        let stdio = |fd: &OwnedFd| -> io::Result<Stdio> { Ok(Stdio::from(fd.try_clone()?)) };
        let mut outs = Vec::new();
        cmd.stdin(stdio(&slave)?);
        if pipe {
            for tag in [1, 2] {
                let (r, w) = sys::pipe()?;
                sys::set_nonblocking(r.as_raw_fd(), true)?;
                outs.push((tag, r));
                match tag {
                    1 => cmd.stdout(w),
                    _ => cmd.stderr(w),
                };
            }
        } else {
            cmd.stdout(stdio(&slave)?).stderr(stdio(&slave)?);
        }
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                // Make the pty (now fd 0) our controlling terminal.
                if !pipe && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                for s in [
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGCHLD,
                    libc::SIGPIPE,
                    libc::SIGTTIN,
                    libc::SIGTTOU,
                ] {
                    libc::signal(s, libc::SIG_DFL);
                }
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigprocmask(libc::SIG_SETMASK, &set, std::ptr::null_mut());
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| too_long(e, &desc))?;
        // The command's ends of its pipes, held by `cmd` too: closed here,
        // so the command's end of file is its own.
        drop(cmd);
        drop(slave);
        sys::set_nonblocking(pty.as_raw_fd(), true)?;
        mlog!("started '{desc}' as pid {}", child.id());
        self.pipe = pipe;
        self.child = Some(Child {
            pid: child.id() as i32,
            pty: Some(pty),
            command: desc,
            status: None,
            pty_open: true,
            outs,
        });
        // Dropping std's handle neither waits nor kills; we reap on SIGCHLD.
        drop(child);
        Ok(())
    }

    fn resize(&mut self, s: WinSize, force_redraw: bool) {
        let Some(ch) = &self.child else { return };
        if s.cols > 0 && s.rows > 0 && s != self.size {
            let _ = sys::set_winsize(ch.fd(), &s);
            self.size = s;
        } else if force_redraw {
            let pgrp = fg_pgrp(ch.fd()).unwrap_or(ch.pid);
            let _ = sys::kill(-pgrp, libc::SIGWINCH);
        }
    }

    fn read_pty(&mut self, buf: &mut [u8]) {
        let want = buf.len().min(self.ring_room());
        let Some(ch) = &mut self.child else { return };
        if !ch.pty_open {
            return;
        }
        if want == 0 {
            return;
        }
        match sys::read(ch.fd(), &mut buf[..want]) {
            Ok(0) => ch.pty_open = false,
            Ok(n) => {
                self.ring.push(&buf[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            // Linux reports EIO once every slave descriptor is closed.
            Err(_) => ch.pty_open = false,
        }
    }

    /// Input bytes the pty has taken: what was accepted, less what is still
    /// queued for it. This, not what was accepted, is what a client may
    /// forget (DESIGN §5.2).
    fn written_to_pty(&self) -> u64 {
        self.input.written() - self.pty_in.len() as u64
    }

    /// Tell the attached client how much of its input the pty has taken.
    fn ack_written(&mut self) {
        let seq = self.written_to_pty();
        if seq == self.acked {
            return;
        }
        self.acked = seq;
        if let Some(i) = self.active() {
            self.conns[i].send(&Msg::Ack { seq });
        }
    }

    /// Drop the input queued for the pty, unwritten: it never reached the
    /// program, so it was never written (acs-evm).
    fn drop_queued_input(&mut self) {
        self.input.rewind(self.pty_in.len());
        self.pty_in.clear();
    }

    fn write_pty(&mut self) {
        let Some(ch) = &mut self.child else { return };
        if !ch.pty_open && !self.pipe {
            self.drop_queued_input();
            return;
        }
        while !self.pty_in.is_empty() {
            match sys::write(ch.fd(), &self.pty_in) {
                Ok(0) => break,
                Ok(n) => {
                    self.pty_in.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // A command that closed its stdin reads no more: what it
                // was sent is discarded, as ssh discards it (DESIGN §5.5).
                Err(_) if self.pipe => {
                    ch.pty = None;
                    self.pty_in.clear();
                }
                Err(_) => {
                    self.input.rewind(self.pty_in.len());
                    self.pty_in.clear();
                }
            }
        }
        // The client's input ended here, and all of it is written.
        if self.pipe && self.pty_in.is_empty() && self.eof_at == Some(self.input.written()) {
            ch.pty = None;
        }
    }

    /// On pipes: read the command's stdout and stderr into the ring, each
    /// read one record — its tag, its length (`u16` BE), its bytes — so
    /// the one ring and its one offset carry both streams (DESIGN §5.5).
    /// `polled` are their poll entries, in `outs`' order.
    fn read_outs(&mut self, polled: &[libc::pollfd], buf: &mut [u8]) {
        for k in (0..polled.len()).rev() {
            let want = buf.len().min(self.ring_room());
            let Some(ch) = &mut self.child else { return };
            if polled[k].revents == 0 || want <= 3 {
                continue;
            }
            let (tag, fd) = &ch.outs[k];
            match sys::read(fd.as_raw_fd(), &mut buf[3..want]) {
                Ok(n) if n > 0 => {
                    buf[0] = *tag;
                    buf[1..3].copy_from_slice(&(n as u16).to_be_bytes());
                    self.ring.push(&buf[..3 + n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                _ => {
                    ch.outs.remove(k);
                    ch.pty_open = !ch.outs.is_empty();
                }
            }
        }
    }

    /// Queue ring data for the active client as DATA frames until its
    /// buffer holds `high_water` bytes or the ring has no more —
    /// [`OUT_HIGH_WATER`] while the session runs, `usize::MAX` once it is
    /// over. Each
    /// frame's payload is the ring's two slices copied straight into the
    /// buffer, the one copy of the output the master makes (acs-m08z).
    fn pump_output(&mut self, high_water: usize) {
        let Some(a) = self.active() else { return };
        let end = self.ring.end();
        let c = &mut self.conns[a];
        let ConnState::Active { next } = &mut c.state else {
            return;
        };
        while c.out.len() < high_water && *next < end {
            match self.ring.read_from(*next, proto::MAX_CHUNK) {
                Read::Data(x, y) => {
                    proto::encode_data(*next, &[x, y], c.out.tail());
                    *next += (x.len() + y.len()) as u64;
                }
                Read::Gap(start) => *next = start,
                Read::Future => break,
            }
        }
    }

    fn reap(&mut self) {
        if let Some(ch) = &mut self.child {
            if ch.status.is_none() {
                if let Ok(Some(st)) = sys::try_wait(ch.pid) {
                    mlog!("child {} exited with status {st:#x}", ch.pid);
                    ch.status = Some(st);
                }
            }
        }
    }

    fn start_kill(&mut self) {
        let Some(ch) = &self.child else {
            self.cleanup();
            std::process::exit(0);
        };
        self.ending = true;
        if ch.status.is_some() {
            return;
        }
        let pgrp = fg_pgrp(ch.fd());
        let _ = sys::kill(-ch.pid, libc::SIGHUP);
        if let Some(p) = pgrp.filter(|&p| p != ch.pid) {
            let _ = sys::kill(-p, libc::SIGHUP);
            let _ = sys::kill(-p, libc::SIGCONT);
        }
        let _ = sys::kill(-ch.pid, libc::SIGCONT);
        self.kill_deadline = Some(Instant::now() + KILL_GRACE);
    }

    fn hard_kill(&mut self) {
        self.kill_deadline = None;
        if let Some(ch) = &self.child {
            if ch.status.is_none() {
                mlog!("child ignored SIGHUP: SIGKILL");
                if let Some(p) = fg_pgrp(ch.fd()) {
                    let _ = sys::kill(-p, libc::SIGKILL);
                }
                let _ = sys::kill(-ch.pid, libc::SIGKILL);
            }
        }
    }

    /// Keep the socket (and the `.master` file) where clients look for
    /// them (DESIGN §4.1). Runs every [`rebind_every`], and at once when a
    /// master starting for this name prods us with `SIGUSR1`.
    fn check_socket(&mut self) {
        let now = Instant::now();
        self.next_rebind = now + rebind_every();
        let ours = |path: &Path, ino: (u64, u64)| {
            std::fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == ino)
        };
        let master_ino = self.master_file.as_ref().map(|f| f.ino);
        if ours(&self.sock_path, self.sock_ino)
            && master_ino.map_or(true, |ino| ours(&self.master_path, ino))
        {
            if now >= self.next_touch {
                self.next_touch = now + TOUCH_EVERY;
                let _ = sys::touch(&self.sock_path);
                let _ = sys::touch(&self.master_path);
            }
            return;
        }
        // A cleaner may have removed the whole directory: recreate it
        // (with the usual ownership checks) so the session stays reachable
        // instead of lingering unreachable forever.
        let Some(parent) = self.sock_path.parent() else {
            return;
        };
        let dir = match SocketDir::open_at(parent.to_path_buf()) {
            Ok(d) => d,
            Err(e) => {
                mlog!("cannot recreate {}: {e}", parent.display());
                return;
            }
        };
        // Re-bind under the create lock, as `Master::bind` binds: unlocked,
        // a master starting for this name could bind between our look and
        // our bind. Never block the loop on it; try again shortly.
        let _lock = match dir.try_create_lock(&self.session) {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.next_rebind = now + Duration::from_millis(20);
                return;
            }
            Err(e) => {
                mlog!("create lock: {e}");
                return;
            }
        };
        if master_ino.is_some_and(|ino| !ours(&self.master_path, ino)) {
            match MasterFile::take(&self.master_path) {
                Ok(Some(f)) => {
                    mlog!("{} was removed; re-created", self.master_path.display());
                    self.master_file = Some(f);
                }
                Ok(None) => {
                    mlog!(
                        "{} now belongs to another master",
                        self.master_path.display()
                    );
                    self.stand_down();
                    return;
                }
                Err(e) => mlog!("cannot re-create {}: {e}", self.master_path.display()),
            }
        }
        match std::fs::metadata(&self.sock_path) {
            Ok(m) if (m.dev(), m.ino()) == self.sock_ino => return,
            Ok(_) if UnixStream::connect(&self.sock_path).is_ok() => {
                mlog!("socket path now belongs to a live master");
                self.stand_down();
                return;
            }
            // Nothing listens on what is there: a stale file, ours to replace.
            Ok(_) => {
                let _ = std::fs::remove_file(&self.sock_path);
            }
            Err(_) => {}
        }
        match bind(&self.sock_path) {
            Ok((l, ino)) => {
                mlog!("socket was removed; re-bound");
                self.listener = l;
                self.sock_ino = ino;
            }
            Err(e) => mlog!("re-bind failed: {e}"),
        }
    }

    /// The name is demonstrably another master's now: a whole-directory
    /// wipe took the socket and the `.master` file, and a client redialled
    /// before our next check, starting a fresh master (DESIGN §4.1). No
    /// client can reach this session again, so end it rather than keep its
    /// child, pty and ring for good (acs-c152). A client still attached
    /// keeps it until it leaves; the next check ends it then.
    fn stand_down(&mut self) {
        if self.ending {
            return;
        }
        if self.active().is_some() {
            mlog!("name lost to another master; kept while its client is attached");
            return;
        }
        mlog!(
            "session '{}' is unreachable: its name now belongs to another master \
             (its directory was removed); ending it",
            self.session
        );
        self.start_kill();
    }

    fn status(&self) -> StatusInfo {
        let attached = self.active();
        StatusInfo {
            name: self.session.clone(),
            attached: attached.is_some(),
            identity: attached
                .map(|a| self.conns[a].identity.clone())
                .unwrap_or_else(|| self.last_identity.clone()),
            creator: self.creator.clone(),
            created_at: self.created_at,
            idle_secs: self.last_input.elapsed().as_secs(),
            command: self
                .child
                .as_ref()
                .map(|c| c.command.clone())
                .unwrap_or_default(),
            size: self.size,
            version: crate::VERSION.to_string(),
            pid: sys::getpid(),
            pipe: self.pipe,
        }
    }

    /// Only remove the socket if it is still the one we bound.
    fn cleanup(&mut self) {
        if let Ok(m) = std::fs::metadata(&self.sock_path) {
            if (m.dev(), m.ino()) == self.sock_ino {
                let _ = std::fs::remove_file(&self.sock_path);
            }
        }
        // The session is over: a new one may start under this name at once
        // rather than prod us to re-bind. The file stays, as `.lock` does.
        self.master_file = None;
    }

    /// The child is gone and the pty drained: deliver EXIT and leave.
    fn finish(mut self) -> io::Result<()> {
        let status = self.child.as_ref().and_then(|c| c.status).unwrap_or(0);
        mlog!("session ended with status {status:#x}");
        // Stop accepting new clients right away.
        self.cleanup();
        self.pump_output(usize::MAX);
        if let Some(a) = self.active() {
            self.conns[a].send(&Msg::Exit { status });
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.conns.iter().any(|c| !c.out.is_empty() && !c.dead) && Instant::now() < deadline {
            for c in &mut self.conns {
                c.flush();
            }
            let mut fds: Vec<_> = self
                .conns
                .iter()
                .filter(|c| !c.out.is_empty() && !c.dead)
                .map(|c| sys::pollfd(c.stream.as_raw_fd(), libc::POLLOUT))
                .collect();
            if !fds.is_empty() {
                sys::poll(&mut fds, 100)?;
            }
        }
        Ok(())
    }
}

/// acs-5jok: the command reaches the shell as one `-c` argument (as ssh's
/// own remote command does), and Linux execs no single argument of
/// 128 KiB or more (`MAX_ARG_STRLEN`) — whatever `ARG_MAX` says. Bare,
/// that is "Argument list too long" about a list of three, so say which
/// argument, how long it is, and what to do instead.
fn too_long(e: io::Error, line: &str) -> io::Error {
    if e.raw_os_error() != Some(libc::E2BIG) {
        return e;
    }
    io::Error::other(format!(
        "the command is {} bytes, too long for this host to run as one \
         shell command line ({e}); put it in a script on the host and run that",
        line.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression (acs-2mfo): a lost creation race is the `busy` token, not
    /// the words after it. The proxy matched "already has a master", so a
    /// reworded message made a client that lost the race fail with "cannot
    /// start session" instead of connecting to the winner.
    #[test]
    fn a_lost_spawn_race_is_the_busy_token_whatever_its_words() {
        let e = ready_reply("busy: session 's' is taken\n").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
        assert_eq!(e.to_string(), "session 's' is taken");
        // A master from before the token (acs 0.23.0 and earlier) still reads as busy.
        let e = ready_reply("err: session 's' already has a master\n").unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
        // A real failure is not, and loses its prefix.
        let e = ready_reply("err: bind /x: denied\n").unwrap_err();
        assert_ne!(e.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(e.to_string(), "bind /x: denied");
        // Neither is a word that merely starts like the token.
        let e = ready_reply("busybox: no\n").unwrap_err();
        assert_ne!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(ready_reply("ok\n").is_ok());
        let e = ready_reply("").unwrap_err();
        assert!(e.to_string().contains("before it was ready"), "{e}");
    }

    /// Regression (acs-5jok): an exec refused for its size says it was
    /// the command, how long, and what to do; other errors pass as they are.
    #[test]
    fn a_command_too_long_to_exec_says_so() {
        let line = "x".repeat(200_000);
        let e = too_long(io::Error::from_raw_os_error(libc::E2BIG), &line).to_string();
        assert!(
            e.starts_with("the command is 200000 bytes, too long"),
            "{e}"
        );
        assert!(e.contains("put it in a script"), "{e}");
        let other = too_long(io::Error::from_raw_os_error(libc::ENOENT), &line);
        assert_eq!(other.raw_os_error(), Some(libc::ENOENT));
    }

    /// Regression (acs-u3c): output the child wrote just before exiting is
    /// seen by the drain check even though an earlier poll saw nothing —
    /// the check polls afresh instead of trusting that poll's revents.
    #[test]
    fn the_drain_check_sees_output_written_after_the_last_poll() {
        let (master, slave) = sys::openpty().unwrap();
        let m = master.as_raw_fd();
        // The poll the loop made: nothing to read yet.
        let mut p = [sys::pollfd(m, libc::POLLIN)];
        assert_eq!(sys::poll(&mut p, 0).unwrap(), 0);
        // The child's last words, then (as far as the loop knows) its exit.
        sys::write_all(slave.as_raw_fd(), b"last line\r\n").unwrap();
        assert!(!pty_drained(m), "output still to read");
        let mut buf = [0u8; 64];
        assert!(sys::read(m, &mut buf).unwrap() > 0);
        // Read out, with the slave still open (a background job): drained.
        assert!(pty_drained(m));
    }
}
