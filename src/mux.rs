//! The ssh master acs owns (DESIGN §3, §7.1, §12 decision 10, acs-9n3).
//!
//! A full ssh handshake is six to eight round trips plus, on a hardware
//! key, a touch — paid again on every `acs <host>` and on every
//! `acs list <host>`. OpenSSH can skip all of it by opening a second
//! channel on a connection that is already up, and acs keeps one of its
//! own for the purpose: its own `ControlPath`, in its own directory, with
//! its own `ControlPersist`, never the user's.
//!
//! Three rules make that safe, and each is a line of code below:
//!
//! - **A redial never multiplexes** ([`crate::ssh::Call::Redial`]). The
//!   hazard §3 opted out of — a reconnect waiting on a dead multiplexer —
//!   belongs to the redial, and the redial still gets its own connection.
//!   A link that *was* multiplexed takes the master down with it
//!   ([`stop`]) where the master's TCP is the one that just failed — but
//!   only there: see [`crate::client::LinkEnd`], which decides that from
//!   what ended the link, so a channel that broke on a connection still
//!   carrying bytes leaves every sibling session on the master alone
//!   (acs-n1m).
//! - **A batch only joins** ([`crate::ssh::Call::Batch`], [`join`]).
//!   `acs list` over every alias asks a dozen hosts at once, so it never
//!   starts a master — but it rides one that is already up (acs-hmv).
//! - **A master must answer fast or not at all.** Joining one is supposed
//!   to cost a round trip; if the marker does not arrive within
//!   `ACS_CONTROL_FALLBACK_MS` the master is killed and the dial is made
//!   again on a connection of its own (`client::dial`).
//! - **The socket is ours alone.** A control socket is a filesystem object
//!   that grants a shell on the far end, so it lives in a `0700`
//!   directory keyed by our numeric uid, under the same checks the remote
//!   session directory gets (`session::SocketDir`, DESIGN §4.5): not a
//!   symlink, owned by us, and with no ancestor a stranger could swap.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::session::SocketDir;
use crate::sha256::{hex, Sha256};
use crate::ssh::{Call, Transport};
use crate::sys;

/// The shape of what acs asks of its master. It goes into the socket's
/// name, so a master left by an acs that asked for something else is never
/// joined — it is simply a different socket, and the old one expires on
/// its own `ControlPersist`. **Bump it whenever the options in
/// [`Transport::control_opts`] change.**
pub const FORMAT: &str = "acs-mux-1";

/// How long a master outlives its last use, in seconds
/// (`ACS_CONTROL_PERSIST`). Bounded on purpose: nothing else reaps it, so
/// this is what limits how long an authenticated connection can sit idle
/// after acs has gone — including after an `acs` that was killed outright.
pub const DEFAULT_PERSIST_SECS: u64 = 300;

/// How long a dial that joined an existing master may take to produce its
/// marker before acs gives up on the master (`ACS_CONTROL_FALLBACK_MS`).
pub const DEFAULT_FALLBACK_MS: u64 = 2_000;

const HINT: &str = "set ACS_CONTROL_DIR to a private directory";

/// Where acs keeps its control sockets, and how long a master outlives its
/// last use. `None` on a [`Transport`] means: no master, dial as §3 always
/// did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mux {
    pub dir: PathBuf,
    pub persist: u64,
}

/// `$ACS_CONTROL_DIR`, else `/tmp/acs-mux-<uid>` — keyed by the numeric
/// uid, never `$USER` or `$TMPDIR`, for the reasons DESIGN §4.1 gives the
/// remote's directory. Separate from `/tmp/acs-<uid>`: that one holds
/// session sockets and is scanned as such.
pub fn dir_path() -> PathBuf {
    match sys::env_nonempty("ACS_CONTROL_DIR") {
        Some(p) => PathBuf::from(p),
        None => PathBuf::from(format!("/tmp/acs-mux-{}", sys::getuid())),
    }
}

/// `ACS_CONTROL_PERSIST` in seconds; `0` turns multiplexing off entirely.
pub fn persist_secs() -> u64 {
    trimmed_or(
        std::env::var("ACS_CONTROL_PERSIST").ok().as_deref(),
        DEFAULT_PERSIST_SECS,
    )
}

/// [`sys::parse_or`] on the trimmed value: unlike the other knobs, these two
/// have always forgiven surrounding whitespace (` 90 ` is 90), so they keep
/// doing so.
fn trimmed_or<T: std::str::FromStr>(env: Option<&str>, default: T) -> T {
    sys::parse_or(env.map(str::trim), default)
}

/// How long a joined master has to produce a marker before acs stops
/// believing in it (`ACS_CONTROL_FALLBACK_MS`).
pub fn fallback_window() -> Duration {
    Duration::from_millis(trimmed_or(
        std::env::var("ACS_CONTROL_FALLBACK_MS").ok().as_deref(),
        DEFAULT_FALLBACK_MS,
    ))
}

/// Why this transport gets no master, or `None` if nothing objects.
///
/// A port forward is the interesting one: `-L` asked of a *client* of a
/// master is opened by the **master**, which outlives the session (acs-6f5,
/// DESIGN §7.1 promises the opposite — that the listener dies with the ssh
/// child). Rather than leave a port bound after acs has exited, a session
/// that forwards anything keeps its own connection.
fn veto(tr: &Transport) -> Option<String> {
    if tr.transport_cmd.is_some() {
        return Some("the transport is --transport-cmd, not ssh".into());
    }
    if !tr.local_forwards.is_empty() {
        return Some("-L is on this session, and a forward must die with it".into());
    }
    if let Some(o) = tr.user_opts.chunks(2).find_map(|p| match p {
        [flag, v] if flag == "-o" => v.to_str().filter(|o| {
            o.trim_start()
                .split(|c: char| c == '=' || c.is_whitespace())
                .next()
                .is_some_and(|k| {
                    ["LocalForward", "RemoteForward", "DynamicForward"]
                        .iter()
                        .any(|f| k.eq_ignore_ascii_case(f))
                })
        }),
        _ => None,
    }) {
        return Some(format!("-o {o} forwards a port, which must die with it"));
    }
    None
}

/// Give `tr` an acs-owned master where that is safe, and say what was
/// decided — the caller shows it under `-v`.
///
/// Nothing here is fatal: every reason not to multiplex leaves `tr.mux`
/// unset, and the dial is then exactly the one §3 has always made.
pub fn configure(tr: &mut Transport) -> String {
    configure_at(tr, dir_path(), persist_secs())
}

/// [`configure`], with the directory and persist window given rather than
/// read from the environment.
pub fn configure_at(tr: &mut Transport, dir: PathBuf, persist: u64) -> String {
    tr.mux = None;
    if let Some(why) = veto(tr) {
        return format!("no shared ssh master: {why}");
    }
    if persist == 0 {
        return "no shared ssh master: ACS_CONTROL_PERSIST is 0".into();
    }
    if let Err(e) = SocketDir::open_at(dir.clone()) {
        return format!("no shared ssh master: {}", e.with_hint(HINT));
    }
    tr.mux = Some(Mux {
        dir: dir.clone(),
        persist,
    });
    match tr.control_path() {
        Some(p) => format!(
            "shared ssh master at {} (ControlPersist {persist}s)",
            p.display()
        ),
        None => {
            // Only the length can refuse it now, and that is worth saying
            // plainly: the fix is a shorter ACS_CONTROL_DIR.
            tr.mux = None;
            format!(
                "no shared ssh master: a control socket under {} would be longer than the platform limit of {} bytes ({HINT})",
                dir.display(),
                sys::max_socket_path()
            )
        }
    }
}

/// Give a batch call (`acs list` over every alias, DESIGN §7.3) acs's
/// master for this host **only where one is up now** (acs-hmv); `true` if
/// it was. The batch then joins it and never starts one
/// ([`Call::Batch`]). Call it once the alias is resolved, so the socket is
/// the one the session on that host would have opened.
///
/// The `ssh -O check` is what keeps this from costing anything where
/// there is no master, which is most hosts in a listing: with no socket
/// file it is not even run, and where it fails — a socket a killed master
/// left behind — the transport keeps the user's own multiplexing and ssh
/// is spared printing `Control socket connect(…): Connection refused`
/// across the table or the menu before dialling anyway.
pub fn join(tr: &mut Transport) -> bool {
    join_at(tr, dir_path(), persist_secs())
}

/// [`join`], with the directory and persist window given.
pub fn join_at(tr: &mut Transport, dir: PathBuf, persist: u64) -> bool {
    configure_at(tr, dir, persist);
    if !joinable(tr, Call::Batch) {
        tr.mux = None;
    }
    tr.mux.is_some()
}

/// The socket's name: a hash of everything that decides *which connection*
/// it is — the ssh binary, the user's options, the key in use and the
/// destination — so two calls share a master only when they would have
/// authenticated the same way.
///
/// ssh's own `%C` is deliberately not used: it hashes the host, port and
/// remote user but **not** `-i` or `-J`, so two `acs` calls that named
/// different keys would share one authenticated connection.
///
/// `-L` is not in it: side calls never carry a forward (acs-6f5) and a
/// session that does carries no master at all ([`veto`]), so the same host
/// keeps one socket rather than one per forward.
pub fn socket_name(tr: &Transport) -> String {
    let mut h = Sha256::new();
    let feed = |h: &mut Sha256, b: &[u8]| {
        h.update(&(b.len() as u64).to_le_bytes());
        h.update(b);
    };
    feed(&mut h, FORMAT.as_bytes());
    feed(&mut h, tr.ssh.as_bytes());
    for o in &tr.opts() {
        feed(&mut h, o.as_bytes());
    }
    feed(
        &mut h,
        tr.effective_identity().unwrap_or_default().as_bytes(),
    );
    feed(&mut h, tr.destination.as_bytes());
    hex(&h.finish())[..32].to_string()
}

/// Whether a dial of this kind would *join* a master that is up now: the
/// socket is there and a master answers on it. Only then is the short
/// fallback window right — a dial that has to make the connection may
/// still wait on a password or a key touch.
pub fn joinable(tr: &Transport, call: Call) -> bool {
    tr.multiplexes(call) && tr.control_path().is_some_and(|p| p.exists()) && control(tr, "check")
}

/// Kill the master, if there is one: `ssh -O exit`. It talks to the control
/// socket and never to the network, and is bounded by [`CONTROL_DEADLINE`]
/// all the same — a frozen master answers nothing. Harmless when the
/// socket is stale, which is why nothing here checks first.
pub fn stop(tr: &Transport) {
    if tr.control_path().is_some_and(|p| p.exists()) {
        control(tr, "exit");
    }
}

/// How long `ssh -O check|exit` gets. A live master answers in
/// milliseconds; one that is frozen (SIGSTOP, an uninterruptible sleep, a
/// debugger) never does, and must not hold the caller with it.
const CONTROL_DEADLINE: Duration = Duration::from_secs(5);

/// `ssh -O <op>`: did it succeed? A call still running at the deadline is
/// killed and counts as no: not joinable, not stopped.
fn control(tr: &Transport, op: &str) -> bool {
    control_within(tr, op, CONTROL_DEADLINE)
}

fn control_within(tr: &Transport, op: &str, deadline: Duration) -> bool {
    let Some(argv) = tr.control_argv(op) else {
        return false;
    };
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut ch) = sys::spawn(&mut c) else {
        return false;
    };
    let end = std::time::Instant::now() + deadline;
    loop {
        match ch.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) if std::time::Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = ch.kill();
                let _ = ch.wait();
                return false;
            }
        }
    }
}

/// `-o <key>=<value>` as two arguments, where the value may not be UTF-8.
pub(crate) fn opt(key: &str, value: impl AsRef<std::ffi::OsStr>) -> [OsString; 2] {
    let mut v = OsString::from(key);
    v.push("=");
    v.push(value);
    ["-o".into(), v]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn tr() -> Transport {
        let mut t = Transport::new("me@box");
        t.user_opts = ["-p", "2222"].iter().map(OsString::from).collect();
        t
    }

    /// The name must change with anything that decides how the connection
    /// authenticates, or two acs calls that named different keys would
    /// share one authenticated connection.
    #[test]
    fn the_socket_name_follows_everything_that_picks_the_connection() {
        let base = socket_name(&tr());
        assert_eq!(base.len(), 32);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()), "{base}");
        assert_eq!(socket_name(&tr()), base, "the same transport, twice");

        let mut t = tr();
        t.destination = "me@other".into();
        assert_ne!(socket_name(&t), base, "destination");

        let mut t = tr();
        t.ssh = "/opt/ssh".into();
        assert_ne!(socket_name(&t), base, "ssh binary");

        let mut t = tr();
        t.user_opts = ["-p", "2223"].iter().map(OsString::from).collect();
        assert_ne!(socket_name(&t), base, "port");

        let mut t = tr();
        t.identity_file = Some("/keys/a".into());
        let with_key = socket_name(&t);
        assert_ne!(with_key, base, "a configured key");
        t.identity_file = Some("/keys/b".into());
        assert_ne!(socket_name(&t), with_key, "another key");

        // A key the command line names replaces the configured one, so the
        // socket is the one that key would have opened either way.
        let mut cmdline = tr();
        cmdline.user_opts = ["-p", "2222", "-i", "/keys/a"]
            .iter()
            .map(OsString::from)
            .collect();
        cmdline.identity_file = Some("/keys/b".into());
        let mut plain = cmdline.clone();
        plain.identity_file = None;
        assert_eq!(socket_name(&cmdline), socket_name(&plain));
    }

    /// Length-prefixing: `-o A B` must not hash like `-o AB`.
    #[test]
    fn option_boundaries_are_part_of_the_name() {
        let mut a = tr();
        a.user_opts = ["-o", "A", "B"].iter().map(OsString::from).collect();
        let mut b = tr();
        b.user_opts = ["-o", "AB"].iter().map(OsString::from).collect();
        assert_ne!(socket_name(&a), socket_name(&b));
    }

    /// A forward belongs to the session's own ssh (DESIGN §7.1): a master
    /// would open it and keep it bound after acs exits.
    #[test]
    fn a_forward_refuses_the_master() {
        let mut t = tr();
        t.local_forwards = vec!["8080:localhost:80".into()];
        assert!(veto(&t).is_some_and(|w| w.contains("-L")));

        for o in [
            "LocalForward=8080 localhost:80",
            "remoteforward 9090 localhost:90",
            " DynamicForward=1080",
        ] {
            let mut t = tr();
            t.user_opts = vec!["-o".into(), o.into()];
            assert!(veto(&t).is_some(), "{o}");
        }
        // Something that only looks like one is not one.
        let mut t = tr();
        t.user_opts = vec!["-o".into(), "LocalForwardish=1".into()];
        assert!(veto(&t).is_none());
        let mut t = tr();
        t.user_opts = vec!["-J".into(), "LocalForward=1".into()];
        assert!(veto(&t).is_none());
    }

    /// The test hook is not ssh and has no control socket to speak of.
    #[test]
    fn the_transport_hook_never_multiplexes() {
        let mut t = tr();
        t.transport_cmd = Some("sh -c".into());
        let msg = configure_at(&mut t, PathBuf::from("/nonexistent"), 300);
        assert!(t.mux.is_none(), "{msg}");
        assert!(msg.contains("--transport-cmd"), "{msg}");
    }

    #[test]
    fn a_directory_of_our_own_gets_the_master_and_0700() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new();
        let dir = d.path().join("mux");
        let mut t = tr();
        let msg = configure_at(&mut t, dir.clone(), 300);
        assert!(t.mux.is_some(), "{msg}");
        assert!(msg.contains("ControlPersist 300s"), "{msg}");
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700,
            "the control socket grants a shell on the far end"
        );
        let path = t.control_path().unwrap();
        assert_eq!(path.parent().unwrap(), dir);
        assert_eq!(path.file_name().unwrap(), socket_name(&t).as_str());
    }

    /// A directory acs cannot vouch for costs the speed-up, never the
    /// connection: the transport simply keeps the dial §3 always made.
    #[test]
    fn a_directory_that_is_not_ours_costs_only_the_master() {
        let d = TempDir::new();
        let file = d.path().join("notadir");
        std::fs::write(&file, b"").unwrap();
        let mut t = tr();
        let msg = configure_at(&mut t, file, 300);
        assert!(t.mux.is_none(), "{msg}");
        assert!(msg.contains("ACS_CONTROL_DIR"), "{msg}");
        assert!(t.control_path().is_none());
        let v = t.argv(Call::Session, "R");
        assert!(v.contains(&"ControlPath=none".into()), "{v:?}");
    }

    /// A directory somebody else owns is never used, whatever its mode:
    /// the master it holds is not ours to speak to (DESIGN §4.5).
    #[test]
    fn a_directory_owned_by_somebody_else_is_refused() {
        use crate::session::{check_dir, DirError, DirFacts};
        let facts = DirFacts {
            is_symlink: false,
            is_dir: true,
            uid: sys::getuid() + 1,
            mode: 0o700,
        };
        let e = check_dir(&PathBuf::from("/tmp/acs-mux-0"), facts, sys::getuid());
        assert!(matches!(e, Err(DirError::Foreign { .. })), "{e:?}");
        assert!(e.unwrap_err().with_hint(HINT).contains("ACS_CONTROL_DIR"));
    }

    /// A socket longer than `sun_path` would be truncated by ssh into
    /// somebody else's name; acs would rather not multiplex.
    #[test]
    fn a_path_too_long_for_a_unix_socket_is_refused() {
        let d = TempDir::new();
        let deep = d.path().join("x".repeat(sys::max_socket_path()));
        let mut t = tr();
        let msg = configure_at(&mut t, deep, 300);
        assert!(t.mux.is_none(), "{msg}");
        assert!(msg.contains("platform limit"), "{msg}");
    }

    /// A fake ssh whose `-O check` answers `ok`, logging every call to
    /// `calls` beside it.
    fn checker(d: &TempDir, ok: bool) -> OsString {
        use std::os::unix::fs::PermissionsExt;
        let path = d.path().join("ssh");
        let log = d.path().join("calls");
        let st = if ok { 0 } else { 255 };
        std::fs::write(
            &path,
            format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit {st}\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.into()
    }

    /// acs-g1m4: `ssh -O check|exit` against a frozen master used to wait
    /// forever. It now gives up at the deadline, kills the child, and
    /// reports "not joinable" / "not stopped".
    ///
    /// acs-mpoc: on a loaded machine the deadline can pass before the fake
    /// ssh's shell has run at all, so it is killed before it writes its pid
    /// and there is nothing to check. Such a round proves nothing either
    /// way; it is run again with a longer deadline until the fake was seen
    /// frozen, and only then is the kill asserted.
    #[test]
    fn a_frozen_master_does_not_hold_the_control_call() {
        use std::os::unix::fs::PermissionsExt;
        let d = TempDir::new();
        let pidfile = d.path().join("pid");
        let path = d.path().join("ssh");
        // Written whole by `mv`, so a pidfile that exists is never empty.
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho $$ > '{p}.tmp' && mv '{p}.tmp' '{p}'\nexec sleep 60\n",
                p = pidfile.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut t = tr();
        t.ssh = path.into();
        configure_at(&mut t, d.path().join("mux"), 300);
        assert!(t.control_path().is_some());

        for ms in [300, 1_000, 3_000, 9_000] {
            let deadline = Duration::from_millis(ms);
            let t0 = std::time::Instant::now();
            assert!(!control_within(&t, "check", deadline));
            let took = t0.elapsed();
            assert!(took < deadline + Duration::from_secs(10), "{took:?}");

            let Ok(pid) = std::fs::read_to_string(&pidfile) else {
                continue; // killed before it ever ran: try a longer deadline
            };
            let pid: i32 = pid.trim().parse().unwrap();
            assert_eq!(
                unsafe { libc::kill(pid, 0) },
                -1,
                "the frozen ssh must be killed"
            );
            return;
        }
        panic!("the fake ssh never started within any deadline");
    }

    /// acs-hmv: a batch joins the master that is up, and only that one.
    /// Where there is none — no socket, or one a killed master left — it
    /// is given no master at all, so its ssh call is the one it always was.
    #[test]
    fn a_batch_joins_only_a_master_that_answers() {
        let d = TempDir::new();
        let dir = d.path().join("mux");

        // No socket: not even asked.
        let mut t = tr();
        t.ssh = checker(&d, true);
        assert!(!join_at(&mut t, dir.clone(), 300));
        assert!(t.mux.is_none());
        assert!(!d.path().join("calls").exists(), "a check with no socket");
        assert_eq!(t.argv(Call::Batch, "R"), {
            let mut plain = t.clone();
            plain.mux = None;
            plain.argv(Call::Batch, "R")
        });

        // A socket whose master does not answer: a stale file.
        let mut probe = t.clone();
        configure_at(&mut probe, dir.clone(), 300);
        std::fs::write(probe.control_path().unwrap(), b"").unwrap();
        let mut t = tr();
        t.ssh = checker(&d, false);
        assert!(!join_at(&mut t, dir.clone(), 300));
        assert!(t.mux.is_none());
        let asked = std::fs::read_to_string(d.path().join("calls")).unwrap();
        assert!(asked.contains("-O check"), "{asked}");

        // One that does: joined.
        let mut t = tr();
        t.ssh = checker(&d, true);
        assert!(join_at(&mut t, dir.clone(), 300));
        let v = t.argv(Call::Batch, "R");
        assert!(v.contains(&"ControlMaster=no".into()), "{v:?}");
        assert!(!v.contains(&"ControlMaster=auto".into()), "{v:?}");

        // And ACS_CONTROL_PERSIST=0 is no master to join either.
        let mut t = tr();
        t.ssh = checker(&d, true);
        assert!(!join_at(&mut t, dir, 0));
    }

    #[test]
    fn persist_zero_turns_it_off() {
        let d = TempDir::new();
        let mut t = tr();
        let msg = configure_at(&mut t, d.path().to_path_buf(), 0);
        assert!(t.mux.is_none(), "{msg}");
        assert!(msg.contains("ACS_CONTROL_PERSIST"), "{msg}");
        assert_eq!(trimmed_or(Some("0"), DEFAULT_PERSIST_SECS), 0);
        assert_eq!(trimmed_or(Some(" 90 "), DEFAULT_PERSIST_SECS), 90);
        assert_eq!(trimmed_or(None, DEFAULT_PERSIST_SECS), DEFAULT_PERSIST_SECS);
        assert_eq!(
            trimmed_or(Some(""), DEFAULT_PERSIST_SECS),
            DEFAULT_PERSIST_SECS
        );
        assert_eq!(
            trimmed_or(Some("soon"), DEFAULT_PERSIST_SECS),
            DEFAULT_PERSIST_SECS
        );
    }

    #[test]
    fn the_default_directory_is_keyed_by_the_numeric_uid() {
        // Nothing else in the suite sets it, so this is what a user
        // without one gets.
        assert!(std::env::var_os("ACS_CONTROL_DIR").is_none());
        let p = dir_path();
        assert_eq!(p, PathBuf::from(format!("/tmp/acs-mux-{}", sys::getuid())));
        // Never the session directory: that one is listed and pruned.
        assert_ne!(p, SocketDir::default_path());
    }
}
