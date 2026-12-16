//! The master process (DESIGN §4.2, §5.2), driven over its unix socket.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use acs::proto::{AttachKind, Mode, Msg, Resume, Welcome};
use acs::testutil::{hello, poll, wait_idle, wait_until, FrameConn, TempDir};

mod common;
use common::{exe, sh_c, T};

fn sock(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.sock"))
}

/// Start a master and create the session running `command`.
fn start(dir: &Path, name: &str, command: &[&str], identity: &str) -> (FrameConn, Welcome) {
    start_env(dir, name, command, identity, &[])
}

fn start_env(
    dir: &Path,
    name: &str,
    command: &[&str],
    identity: &str,
    env: &[(&str, &str)],
) -> (FrameConn, Welcome) {
    acs::testutil::start_master(&exe(), dir, name, command, identity, env)
}

fn attach(dir: &Path, name: &str, identity: &str, resume: Option<Resume>) -> (FrameConn, Msg) {
    attach_conn(
        FrameConn::connect(&sock(dir, name)).unwrap(),
        name,
        identity,
        resume,
    )
}

fn attach_conn(
    mut c: FrameConn,
    name: &str,
    identity: &str,
    resume: Option<Resume>,
) -> (FrameConn, Msg) {
    let mut h = hello(name, Mode::Attach, identity);
    h.resume = resume;
    c.send(&Msg::Hello(h));
    let m = c.recv_control(T).expect("reply to HELLO");
    (c, m)
}

/// Attach as soon as the socket answers, retrying while it does not.
///
/// **A path that is back is not a socket that is listening** (acs-ryz).
/// `UnixListener::bind` creates the file and then listens, and a `connect`
/// landing between the two is refused — so a test that polls for the file
/// and then attaches has a race, not a wait. It fired: under parallel
/// copies of the suite with `dd` and fork loops beside them, the attach in
/// `socket_is_rebound_after_deletion` came back `Connection refused`.
/// Connecting is the question the test is really asking, so it is the one
/// that is asked, and the connection that answers is the one used.
fn attach_when_bound(dir: &Path, name: &str, identity: &str) -> (FrameConn, Msg) {
    let c = poll(
        T,
        || FrameConn::connect(&sock(dir, name)).ok(),
        || "the socket never answered again",
    );
    attach_conn(c, name, identity, None)
}

fn wait_exit(c: &mut FrameConn) -> i32 {
    c.expect_exit(Duration::from_secs(15))
}

fn wait_gone(path: &Path) {
    wait_until(
        T,
        || !path.exists(),
        || format!("{} still exists", path.display()),
    );
}

/// The master with `pid` is dead within [`T`] (acs-97ox).
fn assert_master_ends(pid: u32) {
    wait_until(
        T,
        || acs::sys::kill(pid as i32, 0).is_err(),
        || format!("master {pid} is still running"),
    );
}

// ---- lifecycle (acs-5v9.9) --------------------------------------------------

#[test]
fn creates_runs_and_reports_exit_status() {
    let t = TempDir::new();
    let (mut c, w) = start(
        t.path(),
        "s",
        &[&sh_c(
            "echo ready:$ACS_SESSION:$TERM; read line; echo got:$line; exit 7",
        )],
        "me@here",
    );
    assert!(w.created);
    assert_eq!(w.session, "s");
    assert_eq!(w.offset, 0);
    c.wait_output("ready:s:xterm-256color", T);
    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"abc\r".to_vec(),
    });
    c.wait_output("got:abc", T);
    let status = wait_exit(&mut c);
    assert_eq!(acs::sys::exit_code(status), 7);
    wait_gone(&sock(t.path(), "s"));
}

#[test]
fn concurrent_starts_produce_one_master() {
    let t = TempDir::new();
    let dir = t.path().to_path_buf();
    let results: Vec<_> = (0..6)
        .map(|_| {
            let dir = dir.clone();
            std::thread::spawn(move || acs::master::spawn(&exe(), &dir, "race"))
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    let ok = results.iter().filter(|r| r.is_ok()).count();
    assert_eq!(ok, 1, "{results:?}");
    for r in results.iter().filter_map(|r| r.as_ref().err()) {
        // The race is lost by token, not by wording (acs-2mfo).
        assert_eq!(r.kind(), std::io::ErrorKind::AlreadyExists, "{r}");
    }
    // The winner answers; create the session and end it.
    let mut c = FrameConn::connect(&sock(&dir, "race")).unwrap();
    let mut h = hello("race", Mode::AttachOrCreate, "me");
    h.command = vec![sh_c("exit 3")];
    c.send(&Msg::Hello(h));
    assert!(matches!(c.recv_control(T), Some(Msg::Welcome(_))));
    assert_eq!(acs::sys::exit_code(wait_exit(&mut c)), 3);
}

#[test]
fn socket_is_rebound_after_deletion() {
    let t = TempDir::new();
    let (mut c, w) = start_env(
        t.path(),
        "rb",
        &[&sh_c("read x; echo got:$x")],
        "me",
        &[("ACS_MASTER_REBIND_MS", "100")],
    );
    std::fs::remove_file(sock(t.path(), "rb")).unwrap();
    // Re-bound means it answers again, not that the path is back: see
    // `attach_when_bound`. The new socket reaches the same session.
    let (mut c2, m) = attach_when_bound(t.path(), "rb", "me");
    assert!(
        matches!(m, Msg::Welcome(ref w2) if w2.instance == w.instance),
        "{m:?}"
    );
    assert!(matches!(c.recv_control(T), Some(Msg::Takeover)));
    c2.send(&Msg::Input {
        seq: 0,
        bytes: b"x\r".to_vec(),
    });
    c2.wait_output("got:x", T);
}

/// The proxy's `connect_or_start`: connect, and start a master while
/// nothing answers, treating a lost race (`AlreadyExists`) as "try again".
fn connect_or_start(dir: &Path, name: &str) -> (FrameConn, Vec<String>) {
    let mut refusals = Vec::new();
    let c = poll(
        T,
        || {
            if let Ok(c) = FrameConn::connect(&sock(dir, name)) {
                return Some(c);
            }
            match acs::master::spawn(&exe(), dir, name) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    refusals.push(e.to_string());
                }
                Err(e) => panic!("spawn: {e}"),
            }
            None
        },
        || "the session never came up",
    );
    (c, refusals)
}

/// A client reconnecting between a cleaner deleting the socket and the
/// master's next check used to start a second master, and with it a
/// second shell, leaving the first running unreachable (acs-lbba). The
/// check is set an hour away here, so only the prod can bring it back.
///
/// "Only the prod" is not timed (acs-ci9u): it used to be a 10 s bound, a
/// figure a starved host can reach on its own. Against an hour, the
/// helper's own `T` deadline already tells the two apart, and the refused
/// spawn is the prod being what answered.
#[test]
fn a_reconnect_after_the_socket_is_deleted_finds_the_same_shell() {
    let t = TempDir::new();
    let (mut c, w) = start_env(
        t.path(),
        "lb",
        &[&sh_c("read x; echo got:$x")],
        "me",
        &[("ACS_MASTER_REBIND_MS", "3600000")],
    );
    std::fs::remove_file(sock(t.path(), "lb")).unwrap();
    let (c2, refusals) = connect_or_start(t.path(), "lb");
    assert!(!refusals.is_empty(), "no master was refused");
    let (mut c2, m) = attach_conn(c2, "lb", "me", None);
    assert!(
        matches!(m, Msg::Welcome(ref w2) if w2.instance == w.instance && !w2.created),
        "a second session was started: {m:?}"
    );
    assert!(matches!(c.recv_control(T), Some(Msg::Takeover)));
    c2.send(&Msg::Input {
        seq: 0,
        bytes: b"x\r".to_vec(),
    });
    c2.wait_output("got:x", T);
}

/// Once the session is over its `.master` lock is free again, so the name
/// can be started afresh.
#[test]
fn a_finished_session_frees_its_name() {
    let t = TempDir::new();
    let (mut c, _) = start(t.path(), "fin", &[&sh_c("exit 0")], "me");
    wait_exit(&mut c);
    wait_gone(&sock(t.path(), "fin"));
    acs::master::spawn(&exe(), t.path(), "fin").expect("a fresh master");
}

#[test]
fn socket_directory_is_recreated_after_deletion() {
    let t = TempDir::new();
    let dir = t.path().join("s");
    let (_c, w) = start_env(
        &dir,
        "gone",
        &[&sh_c("sleep 30")],
        "me",
        &[("ACS_MASTER_REBIND_MS", "100")],
    );
    std::fs::remove_dir_all(&dir).unwrap();
    wait_until(
        T,
        || sock(&dir, "gone").exists(),
        || "socket directory never recreated",
    );
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
    // As above: the path being back is not the socket listening yet.
    let (_c2, m) = attach_when_bound(&dir, "gone", "me");
    assert!(
        matches!(m, Msg::Welcome(ref x) if x.instance == w.instance),
        "{m:?}"
    );
}

/// Regression (acs-c152): a whole-directory wipe takes the socket and the
/// `.master` file, and a client redialling before the old master's next
/// check starts a second master, which takes both. The old master used to
/// log "now belongs to another master" and keep its shell, pty and ring
/// for good, unreachable. It now ends the session it can no longer serve.
///
/// The check is set an hour away so the old master cannot win the name
/// back first; `SIGUSR1` runs it on demand, repeated so a check landing
/// before the client's detach is seen cannot hang the test.
#[test]
fn a_master_whose_name_was_taken_after_a_wipe_stands_down() {
    let t = TempDir::new();
    let dir = t.path().join("s");
    let (mut c, w) = start_env(
        &dir,
        "wp",
        &[&sh_c("echo PID:$$; exec sleep 300")],
        "me",
        &[("ACS_MASTER_REBIND_MS", "3600000")],
    );
    c.wait_output("PID:", T);
    let out = String::from_utf8_lossy(&c.output).into_owned();
    let child: i32 = out
        .split("PID:")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {out:?}"));
    let old = acs::testutil::session_pid(&sock(&dir, "wp")).unwrap() as i32;
    c.send(&Msg::Detach);
    drop(c);

    std::fs::remove_dir_all(&dir).unwrap();
    let (_c2, w2) = start_env(&dir, "wp", &[&sh_c("sleep 30")], "me", &[]);
    assert_ne!(w2.instance, w.instance, "the old master answered");

    wait_until(
        T,
        || {
            let _ = acs::sys::kill(old, libc::SIGUSR1);
            acs::sys::kill(child, 0).is_err()
        },
        || "the old master kept its unreachable shell",
    );
    wait_until(
        T,
        || acs::sys::kill(old, 0).is_err(),
        || "the old master never exited",
    );
    // The new session is untouched.
    let (_c3, m) = attach(&dir, "wp", "me", None);
    assert!(
        matches!(m, Msg::Welcome(ref x) if x.instance == w2.instance),
        "{m:?}"
    );
}

#[test]
fn attach_to_a_session_that_is_not_there() {
    let t = TempDir::new();
    acs::master::spawn(&exe(), t.path(), "empty").unwrap();
    let (_c, m) = attach(t.path(), "empty", "me", None);
    assert!(
        matches!(
            m,
            Msg::Error {
                code: acs::proto::err::NO_SESSION,
                ..
            }
        ),
        "{m:?}"
    );
}

#[test]
fn master_rejects_a_mismatched_protocol() {
    let t = TempDir::new();
    let (_c, _) = start(t.path(), "pm", &[&sh_c("sleep 30")], "me");
    let mut c = FrameConn::connect(&sock(t.path(), "pm")).unwrap();
    let mut h = hello("pm", Mode::Attach, "me");
    h.proto = 999;
    c.send(&Msg::Hello(h));
    match c.recv_control(T) {
        Some(Msg::Error { code, message }) => {
            assert_eq!(code, acs::proto::err::PROTO_MISMATCH);
            assert!(message.contains("finish or kill"), "{message}");
        }
        other => panic!("{other:?}"),
    }
}

// ---- session protocol (acs-5v9.10) ------------------------------------------

/// Numbers of the `#<i>#` ticks in `out`, in order — the shared reader
/// (`common::numbers`, acs-2dc), so a tick the snapshot cut in half is left
/// out rather than read as a smaller number (acs-mkb). This file used to
/// carry its own copy, which parsed a truncated `n17` of `n175` as 17.
fn numbers(out: &[u8]) -> Vec<u64> {
    common::numbers(&String::from_utf8_lossy(out))
}

/// Prints `#1#`, `#2#`, … — the shape `common::numbers` reads.
const TICKER: &str = "i=0; while true; do i=$((i+1)); echo \"#$i#\"; sleep 0.02; done";

#[test]
fn numbers_leaves_out_a_tick_the_snapshot_cut_in_half() {
    assert_eq!(numbers(b"#1#\r\n#2#\r\n#3#\r\n"), [1, 2, 3]);
    // `#175#` cut after `#17`: not a 17, and so not a gap.
    assert_eq!(numbers(b"#173#\r\n#174#\r\n#17"), [173, 174]);
    assert_eq!(numbers(b"#173#\r\n#174#\r\n#"), [173, 174]);
}

#[test]
fn resume_replays_exactly_the_missed_bytes() {
    let t = TempDir::new();
    let (mut a, w) = start(t.path(), "r", &[&sh_c(TICKER)], "me");
    a.wait_output("#3#\r\n", T);
    let seen = a.next_offset.unwrap();
    let before = a.output.clone();
    drop(a); // the link drops: no DETACH
    std::thread::sleep(Duration::from_millis(300));

    let (mut b, m) = attach(
        t.path(),
        "r",
        "me",
        Some(Resume {
            instance: w.instance,
            offset: seen,
        }),
    );
    match m {
        Msg::Welcome(x) => {
            assert_eq!(x.kind, AttachKind::Resumed);
            assert_eq!(x.offset, seen);
            assert!(!x.created);
        }
        other => panic!("{other:?}"),
    }
    b.next_offset = Some(seen);
    let target = format!("#{}#\r\n", numbers(&before).last().unwrap() + 20);
    b.wait_output(&target, T);
    let mut all = before;
    all.extend_from_slice(&b.output);
    let n = numbers(&all);
    assert_eq!(
        n,
        (1..=n.len() as u64).collect::<Vec<_>>(),
        "lines lost or repeated"
    );
}

#[test]
fn overwritten_offset_is_a_gap_and_other_instance_is_fresh() {
    let t = TempDir::new();
    let (a, w) = start_env(
        t.path(),
        "g",
        &[&sh_c(
            "head -c 100000 /dev/zero | tr '\\0' x; echo; echo done; sleep 30",
        )],
        "me",
        &[("ACS_RING", "4096")],
    );
    drop(a);
    std::thread::sleep(Duration::from_millis(500));
    let (_b, m) = attach(
        t.path(),
        "g",
        "me",
        Some(Resume {
            instance: w.instance,
            offset: 0,
        }),
    );
    match m {
        Msg::Welcome(x) => {
            assert_eq!(x.kind, AttachKind::Gap);
            // Offset 0 fell out of the 4 KiB ring: more than that was written.
            assert!(x.offset > 4096, "{}", x.offset);
        }
        other => panic!("{other:?}"),
    }
    let (_c, m) = attach(
        t.path(),
        "g",
        "me",
        Some(Resume {
            instance: w.instance ^ 1,
            offset: 0,
        }),
    );
    assert!(
        matches!(m, Msg::Welcome(ref x) if x.kind == AttachKind::Fresh),
        "{m:?}"
    );
}

#[test]
fn takeover_same_identity_is_silent_other_identity_is_busy() {
    let t = TempDir::new();
    let (mut a, _) = start(t.path(), "tk", &[&sh_c("sleep 30")], "me@one");
    a.send(&Msg::Ping(42));
    assert!(matches!(a.recv(T), Some(Msg::Pong(42))));

    // Someone else: BUSY, and the first client is untouched.
    let (mut b, m) = attach(t.path(), "tk", "alice@two", None);
    assert!(
        matches!(m, Msg::Busy { ref identity, .. } if identity == "me@one"),
        "{m:?}"
    );
    a.send(&Msg::Ping(1));
    assert!(matches!(a.recv(T), Some(Msg::Pong(1))));

    // Forcing takes over.
    let mut h = hello("tk", Mode::Attach, "alice@two");
    h.force = true;
    b.send(&Msg::Hello(h));
    assert!(matches!(b.recv_control(T), Some(Msg::Welcome(_))));
    assert!(matches!(a.recv_control(T), Some(Msg::Takeover)));

    // The same identity takes over silently.
    let (_c, m) = attach(t.path(), "tk", "alice@two", None);
    assert!(matches!(m, Msg::Welcome(_)), "{m:?}");
    assert!(matches!(b.recv_control(T), Some(Msg::Takeover)));
}

#[test]
fn kill_escalates_to_sigkill_for_a_group_ignoring_sighup() {
    let t = TempDir::new();
    let (mut a, _) = start(
        t.path(),
        "k",
        &[&sh_c("trap '' HUP; echo armed; sleep 1000")],
        "me",
    );
    a.wait_output("armed", T);
    let t0 = Instant::now();
    a.send(&Msg::Kill {
        identity: "me".into(),
        force: true,
    });
    let status = wait_exit(&mut a);
    assert!(
        t0.elapsed() >= Duration::from_millis(2500),
        "{:?}",
        t0.elapsed()
    );
    assert_eq!(acs::sys::exit_code(status), 128 + libc::SIGKILL as u8);
    wait_gone(&sock(t.path(), "k"));
}

/// "Quickly" means the SIGHUP ended it, without the escalation after the
/// 3 s grace that the test above waits out. That used to be read off the
/// clock — under 2 s — which a loaded host breaks by starving the master or
/// the test, however promptly the master acts (acs-ci9u). The exit status
/// says it instead: 128 + SIGHUP is a session the hangup ended, where one
/// that sat out the grace would report 128 + SIGKILL.
#[test]
fn kill_ends_a_normal_session_quickly() {
    let t = TempDir::new();
    let (mut a, _) = start(t.path(), "k2", &[&sh_c("echo armed; sleep 1000")], "me");
    a.wait_output("armed", T);
    a.send(&Msg::Kill {
        identity: "me".into(),
        force: true,
    });
    let status = wait_exit(&mut a);
    assert_eq!(acs::sys::exit_code(status), 128 + libc::SIGHUP as u8);
}

#[test]
fn backpressure_engages_for_a_stalled_client() {
    let t = TempDir::new();
    let total = 3_000_000;
    let cmd = format!("head -c {total} /dev/zero | tr '\\0' x; printf END; sleep 30");
    let (mut a, _) = start_env(
        t.path(),
        "bp",
        &[&sh_c(&cmd)],
        "me",
        &[("ACS_RING", "65536")],
    );
    // Do not read for a while: the master must stop reading the pty rather
    // than overwrite what we have not received.
    a.set_paused(true);
    std::thread::sleep(Duration::from_secs(1));
    a.set_paused(false);
    a.wait_output("END", Duration::from_secs(30));
    let xs = a.output.iter().filter(|&&b| b == b'x').count();
    assert_eq!(xs, total, "output lost despite backpressure");
}

#[test]
fn no_backpressure_while_detached() {
    let t = TempDir::new();
    let marker = t.path().join("done");
    let cmd = format!(
        "head -c 3000000 /dev/zero | tr '\\0' x; touch {}; sleep 30",
        marker.display()
    );
    let (mut a, _) = start_env(
        t.path(),
        "nb",
        &[&sh_c(&cmd)],
        "me",
        &[("ACS_RING", "65536")],
    );
    a.send(&Msg::Detach);
    wait_until(T, || marker.exists(), || "program blocked while detached");
}

/// Fast liveness timers for the master (DESIGN §5.3).
const FAST_LIVENESS: &[(&str, &str)] = &[("ACS_PING_MS", "200"), ("ACS_DEAD_MS", "800")];

/// Regression (acs-ode): a client that stops reading and writing without
/// closing — a laptop powered off, no FIN reaching the host — is given up
/// after the dead interval, so the program is no longer held back.
#[test]
fn a_client_that_vanishes_without_closing_is_dropped() {
    let t = TempDir::new();
    let marker = t.path().join("done");
    let cmd = format!(
        "head -c 3000000 /dev/zero | tr '\\0' x; touch {}; sleep 30",
        marker.display()
    );
    let mut env = FAST_LIVENESS.to_vec();
    env.push(("ACS_RING", "65536"));
    acs::master::spawn_with_env(&exe(), t.path(), "gone", &env).unwrap();
    let mut s = std::os::unix::net::UnixStream::connect(sock(t.path(), "gone")).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let mut h = hello("gone", Mode::AttachOrCreate, "me");
    h.command = vec![sh_c(&cmd)];
    std::io::Write::write_all(&mut s, &Msg::Hello(h).to_bytes()).unwrap();
    // Never read, never write, never close.
    wait_until(
        T,
        || marker.exists(),
        || "program blocked by a vanished client",
    );
    // The master hung up on it.
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match std::io::Read::read(&mut s, &mut buf) {
            Ok(0) => break,
            Ok(_) => {}
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The master pings a silent client (acs-ode), and one that answers stays
/// attached past the dead interval.
#[test]
fn the_master_pings_and_keeps_a_client_that_answers() {
    let t = TempDir::new();
    let (mut a, w) = start_env(
        t.path(),
        "ping",
        &[&sh_c("while read l; do echo got:$l; done")],
        "me",
        FAST_LIVENESS,
    );
    // FrameConn answers each PING; wait well past the dead interval.
    let _ = a.recv_control(Duration::from_millis(2000));
    a.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"still\r".to_vec(),
    });
    a.wait_output("got:still", T);
}

/// The master sends PING to an attached client that says nothing (acs-ode).
#[test]
fn the_master_pings_a_silent_client() {
    let t = TempDir::new();
    acs::master::spawn_with_env(&exe(), t.path(), "p", FAST_LIVENESS).unwrap();
    let mut s = std::os::unix::net::UnixStream::connect(sock(t.path(), "p")).unwrap();
    let mut h = hello("p", Mode::AttachOrCreate, "me");
    h.command = vec![sh_c("sleep 30")];
    std::io::Write::write_all(&mut s, &Msg::Hello(h).to_bytes()).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    let mut dec = acs::proto::Decoder::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match dec.next_msg().unwrap() {
            Some(Msg::Ping(_)) => return,
            Some(_) => continue,
            None => {}
        }
        let n = std::io::Read::read(&mut s, &mut buf).expect("a PING in time");
        assert!(n > 0, "closed before a PING");
        dec.push(&buf[..n]);
    }
}

/// Regression (acs-009c): a program that reads none of its input for
/// longer than the dead interval does not cost the client its link. Past
/// 1 MiB of queued input the master stops reading the client's socket,
/// so the client's PONGs go unread too — and the master used to count that
/// silence, its own, as the client's, drop the connection and force a
/// redial. A paused pager or a blocked pipe is all it took.
#[test]
fn a_program_not_reading_its_input_does_not_drop_the_client() {
    let t = TempDir::new();
    const CHUNK: usize = 64 * 1024;
    const TOTAL: usize = (1 << 20) + 4 * CHUNK;
    // acs-97ox: a test killed before it reads `drained` leaves `head` waiting
    // for input for good, and the master with it (a detached session lives
    // on). The shell ends itself after this long, and the master follows.
    const WATCHDOG: u64 = 120;
    let (mut c, w) = start_env(
        t.path(),
        "deaf",
        // Reads nothing for several dead intervals, then all of it.
        &[&sh_c(&format!(
            "stty -echo -icanon min 1 time 0; echo ready; \
             (sleep {WATCHDOG}; kill $$) & sleep 3; \
             head -c {TOTAL} >/dev/null; echo drained"
        ))],
        "me",
        FAST_LIVENESS,
    );
    let pid = acs::testutil::session_pid(&sock(t.path(), "deaf")).expect("the master's pid");
    c.wait_output("ready", T);
    let mut seq = w.input_seq;
    for _ in 0..TOTAL / CHUNK {
        c.send(&Msg::Input {
            seq,
            bytes: vec![b'x'; CHUNK],
        });
        seq += CHUNK as u64;
    }
    c.wait_output("drained", T);
    // acs-97ox: the master is gone once its session has ended and the client
    // has gone, success or not; one left behind outlives the test for hours.
    assert_eq!(wait_exit(&mut c), 0);
    drop(c);
    assert_master_ends(pid);
}

/// Regression (acs-evm): an ACK means the pty took the bytes. A program in
/// raw mode that never reads fills its terminal's input buffer, and the
/// master acknowledges only what the pty took — it used to acknowledge
/// input the moment it queued it, and a queued write that is then dropped
/// (the terminal hangs up) would be lost for good, since the client never
/// sends acknowledged input again.
#[test]
fn input_is_acked_only_as_fast_as_the_pty_takes_it() {
    let t = TempDir::new();
    let (mut c, w) = start(
        t.path(),
        "ack",
        // Says it is ready, then closes every descriptor of its terminal.
        &[&sh_c(
            "stty -echo -icanon min 1 time 0; echo ready; sleep 5",
        )],
        "me",
    );
    c.wait_output("ready", T);
    let n: usize = 200_000;
    let end = w.input_seq + n as u64;
    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: vec![b'x'; n],
    });
    let mut acked = None;
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if let Some(Msg::Ack { seq }) = c.recv(Duration::from_millis(200)) {
            assert!(seq < end, "acked {seq}: input the pty never took");
            acked = Some(seq);
        }
    }
    // An upper bound alone passes against a master that never acks at all
    // (acs-n7w9): what the terminal did take must be acknowledged, and that
    // is about its input buffer — some 1 KiB on macOS, 12–16 KiB on Linux.
    let acked = acked.expect("no ACK for the input the pty took") - w.input_seq;
    assert!(
        (512..=1 << 17).contains(&acked),
        "acked {acked} of {n}: not about a pty input buffer"
    );
}

#[test]
fn resize_reaches_the_program() {
    let t = TempDir::new();
    let (mut a, w) = start(t.path(), "rs", &[&sh_c("read x; stty size")], "me");
    a.send(&Msg::Resize(acs::proto::WinSize {
        cols: 100,
        rows: 30,
        xpixel: 0,
        ypixel: 0,
    }));
    a.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"\r".to_vec(),
    });
    a.wait_output("30 100", T);
}

#[test]
fn fresh_attach_forces_a_redraw() {
    let t = TempDir::new();
    let (mut a, _) = start(
        t.path(),
        "fr",
        &[&sh_c(
            "trap 'echo WINCH' WINCH; echo ready; while :; do sleep 0.1; done",
        )],
        "me",
    );
    a.wait_output("ready", T);
    drop(a);
    // Same size as before: only the forced SIGWINCH can cause a redraw.
    let (mut b, m) = attach(t.path(), "fr", "me", None);
    assert!(
        matches!(m, Msg::Welcome(ref x) if x.kind == AttachKind::Fresh),
        "{m:?}"
    );
    b.wait_output("WINCH", T);
}

#[test]
fn duplicate_input_after_a_resend_is_written_once() {
    let t = TempDir::new();
    let (mut a, w) = start(t.path(), "in", &[&sh_c("read x; echo got:$x")], "me");
    let s = w.input_seq;
    a.send(&Msg::Input {
        seq: s,
        bytes: b"ab".to_vec(),
    });
    // A reconnecting client resends overlapping bytes.
    a.send(&Msg::Input {
        seq: s,
        bytes: b"abc\r".to_vec(),
    });
    a.wait_output("got:abc", T);
    match a.recv_control(T) {
        Some(Msg::Exit { .. }) => {}
        other => panic!("{other:?}"),
    }
}

// ---- bug hunt 2026-09-18 -----------------------------------------------------

/// Regression (acs-u3c): the child's last line, written just before it
/// exits, reaches the client — the pty is only declared drained by a quiet
/// poll after the exit was seen, not by the poll SIGCHLD cut short.
#[test]
fn the_last_output_before_exit_is_never_lost() {
    // A burst right before the exit leaves the most in flight. Still 100
    // runs, but ten at a time (acs-dz3r): each is its own master in its own
    // directory, so they share nothing, and the load they put on each other
    // only widens the window between the last write and the exit.
    const RUNS: usize = 100;
    const LANES: usize = 10;
    std::thread::scope(|s| {
        for lane in 0..LANES {
            s.spawn(move || {
                for i in (lane..RUNS).step_by(LANES) {
                    let t = TempDir::new();
                    let cmd = format!("head -c 30000 /dev/zero | tr '\\0' y; echo last-{i}");
                    let (mut c, _) = start(t.path(), "e", &[&sh_c(&cmd)], "me");
                    let status = wait_exit(&mut c);
                    assert_eq!(acs::sys::exit_code(status), 0, "run {i}");
                    let out = String::from_utf8_lossy(&c.output);
                    assert!(
                        out.contains(&format!("last-{i}")),
                        "run {i}: output ends {:?}",
                        &out[out.len().saturating_sub(40)..]
                    );
                }
            });
        }
    });
}

/// Regression (acs-gkl): while a stalled client has the ring full, a pty
/// that hangs up (the child died) must not make the master spin.
#[test]
fn a_hangup_while_the_client_is_stalled_does_not_spin_the_master() {
    let t = TempDir::new();
    let (mut a, _) = start_env(
        t.path(),
        "hs",
        &[&sh_c("echo PID:$$; exec yes")],
        "me",
        &[("ACS_RING", "65536")],
    );
    a.wait_output("PID:", T);
    let out = String::from_utf8_lossy(&a.output).into_owned();
    let pid: i32 = out
        .split("PID:")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no pid in {out:?}"));
    // Stall: the client socket, its buffer and the ring fill; `yes` blocks.
    a.set_paused(true);
    std::thread::sleep(Duration::from_millis(1500));
    // The child dies; its pty hangs up while nothing can be read.
    acs::sys::kill(pid, libc::SIGKILL).unwrap();
    let master = acs::testutil::session_pid(&sock(t.path(), "hs")).unwrap();
    wait_idle(master, "master");
    // Once idle, it stays idle. An upper bound on CPU time, unlike one on
    // wall time, is one load cannot push up: a starved process only gets
    // less of the CPU. Load can only hide a spin, never invent one.
    let burnt = acs::testutil::cpu_over(master, Duration::from_secs(1));
    assert!(
        burnt < Duration::from_millis(300),
        "master used {burnt:?} of CPU in 1 s while waiting"
    );
    // Reading again, the client gets the rest and the exit.
    a.set_paused(false);
    let status = wait_exit(&mut a);
    assert_eq!(status & 0x7f, libc::SIGKILL, "{status:#x}");
}

/// Regression (acs-d1v): frames a taken-over client still sends — INPUT,
/// RESIZE, KILL — are ignored, and the new client's input is not mistaken
/// for a duplicate.
#[test]
fn a_taken_over_client_is_not_listened_to() {
    let t = TempDir::new();
    // Much output at once, so a stalled old client keeps its connection
    // open (Closing, with output queued) after the takeover.
    let (mut a, wa) = start(
        t.path(),
        "to",
        &[
            &sh_c("stty -echo; sleep 0.3; head -c 400000 /dev/zero | tr '\\0' y; echo; while read l; do echo got:$l; done"),
        ],
        "me@one",
    );
    a.set_paused(true);
    std::thread::sleep(Duration::from_millis(1000));
    let (mut b, m) = attach(t.path(), "to", "me@one", None);
    let Msg::Welcome(wb) = m else { panic!("{m:?}") };
    // The old client, not yet gone, still sends — then leaves.
    let _ = a.try_send(&Msg::Input {
        seq: wa.input_seq,
        bytes: b"evil\r".to_vec(),
    });
    let _ = a.try_send(&Msg::Resize(acs::proto::WinSize {
        cols: 20,
        rows: 5,
        xpixel: 0,
        ypixel: 0,
    }));
    let _ = a.try_send(&Msg::Kill {
        identity: "me".into(),
        force: true,
    });
    drop(a);
    std::thread::sleep(Duration::from_millis(300));
    // The session lives, and the new client's first input counts.
    b.send(&Msg::Input {
        seq: wb.input_seq,
        bytes: b"good\r".to_vec(),
    });
    b.wait_output("got:good", T);
    let out = String::from_utf8_lossy(&b.output).into_owned();
    assert!(!out.contains("got:evil"), "{out:?}");
    assert!(acs::testutil::session_pid(&sock(t.path(), "to")).is_ok());
}

/// acs-fbo: a KILL that has not said who it is gets nowhere, and a
/// connection the master has just refused with BUSY cannot destroy the very
/// session it was denied. Before this, five bytes on the socket did it.
#[test]
fn a_kill_from_outside_is_refused_while_someone_else_is_attached() {
    let t = TempDir::new();
    let (mut alice, _) = start(
        t.path(),
        "s",
        &[&sh_c("echo armed; sleep 1000")],
        "alice@laptop",
    );
    alice.wait_output("armed", T);

    // Someone else asks to attach and is told the session is taken.
    let mut bob = FrameConn::connect(&sock(t.path(), "s")).unwrap();
    bob.send(&Msg::Hello(hello("s", Mode::Attach, "bob@desk")));
    assert!(
        matches!(bob.recv_control(T), Some(Msg::Busy { identity, .. }) if identity == "alice@laptop")
    );

    // On that same refused connection, a kill is refused the same way.
    bob.send(&Msg::Kill {
        identity: "bob@desk".into(),
        force: false,
    });
    assert!(
        matches!(bob.recv_control(T), Some(Msg::Busy { identity, .. }) if identity == "alice@laptop"),
        "a refused client ended the session it was denied"
    );

    // An anonymous kill is refused too: it names nobody, so it is nobody.
    let mut anon = FrameConn::connect(&sock(t.path(), "s")).unwrap();
    anon.send(&Msg::Kill {
        identity: String::new(),
        force: false,
    });
    assert!(matches!(anon.recv_control(T), Some(Msg::Busy { .. })));

    // Alice's session is still there, and still hers.
    std::thread::sleep(Duration::from_millis(300));
    assert!(sock(t.path(), "s").exists(), "the session was ended");
    alice.send(&Msg::Input {
        seq: 0,
        bytes: b"echo alive\r".to_vec(),
    });
    alice.wait_output("alive", T);
}

/// acs-fbo: agreeing to take the session ends it, as `--force` does for a
/// takeover, and the asker's connection is held until the master is gone.
#[test]
fn a_kill_from_outside_goes_through_with_force_or_the_same_identity() {
    let t = TempDir::new();
    let (mut alice, _) = start(
        t.path(),
        "s",
        &[&sh_c("echo armed; sleep 1000")],
        "alice@laptop",
    );
    alice.wait_output("armed", T);

    let mut bob = FrameConn::connect(&sock(t.path(), "s")).unwrap();
    bob.send(&Msg::Kill {
        identity: "bob@desk".into(),
        force: true,
    });
    // Held open until the session is really gone, then closed.
    assert!(bob.closed(T), "the killer's connection was not held");
    wait_gone(&sock(t.path(), "s"));

    // And a second terminal of the same person needs no force.
    let (mut me, _) = start(
        t.path(),
        "s2",
        &[&sh_c("echo armed; sleep 1000")],
        "alice@laptop",
    );
    me.wait_output("armed", T);
    let mut other = FrameConn::connect(&sock(t.path(), "s2")).unwrap();
    other.send(&Msg::Kill {
        identity: "alice@laptop".into(),
        force: false,
    });
    assert!(other.closed(T));
    wait_gone(&sock(t.path(), "s2"));
}

/// acs-hpf: an INPUT frame whose sequence cannot be one is a malformed
/// frame, not a reason to poison the master's counter or abort it.
#[test]
fn an_input_sequence_that_cannot_fit_is_refused_and_the_session_lives() {
    let t = TempDir::new();
    let (mut a, _) = start(
        t.path(),
        "ovf",
        &[&sh_c("echo armed; while read l; do echo got:$l; done")],
        "me",
    );
    a.wait_output("armed", T);

    // A second connection sends the hostile frame, so the first keeps its
    // place and we can see the session survive.
    let mut b = FrameConn::connect(&sock(t.path(), "ovf")).unwrap();
    b.send(&Msg::Hello(hello("ovf", Mode::Attach, "me")));
    assert!(matches!(b.recv_control(T), Some(Msg::Welcome(_))));
    b.send(&Msg::Input {
        seq: u64::MAX,
        bytes: b"boom".to_vec(),
    });
    match b.recv_control(T) {
        Some(Msg::Error { code, .. }) => assert_eq!(code, acs::proto::err::BAD_REQUEST),
        other => panic!("expected an ERROR, got {other:?}"),
    }

    // The master is still there and still working.
    std::thread::sleep(Duration::from_millis(200));
    assert!(sock(t.path(), "ovf").exists(), "the master died");
    let mut c = FrameConn::connect(&sock(t.path(), "ovf")).unwrap();
    c.send(&Msg::Hello(hello("ovf", Mode::Attach, "me")));
    let w = match c.recv_control(T) {
        Some(Msg::Welcome(w)) => w,
        other => panic!("expected WELCOME, got {other:?}"),
    };
    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"alive\r".to_vec(),
    });
    c.wait_output("got:alive", T);
}

/// acs-zxep: a frame that fits but jumps the counter to next to
/// `u64::MAX` used to be taken whole, and every client after it was
/// welcomed at a position with no room for its input. The jump is refused
/// and the next client is welcomed where the input really is.
#[test]
fn a_forward_jump_past_the_bound_is_refused_and_does_not_poison_the_counter() {
    let t = TempDir::new();
    let (mut a, _) = start(
        t.path(),
        "jmp",
        &[&sh_c("echo armed; while read l; do echo got:$l; done")],
        "me",
    );
    a.wait_output("armed", T);

    let mut b = FrameConn::connect(&sock(t.path(), "jmp")).unwrap();
    b.send(&Msg::Hello(hello("jmp", Mode::Attach, "me")));
    let before = match b.recv_control(T) {
        Some(Msg::Welcome(w)) => w.input_seq,
        other => panic!("expected WELCOME, got {other:?}"),
    };
    b.send(&Msg::Input {
        seq: u64::MAX - 10,
        bytes: b"boom".to_vec(),
    });
    match b.recv_control(T) {
        Some(Msg::Error { code, .. }) => assert_eq!(code, acs::proto::err::BAD_REQUEST),
        other => panic!("expected an ERROR, got {other:?}"),
    }

    std::thread::sleep(Duration::from_millis(200));
    let mut c = FrameConn::connect(&sock(t.path(), "jmp")).unwrap();
    c.send(&Msg::Hello(hello("jmp", Mode::Attach, "me")));
    let w = match c.recv_control(T) {
        Some(Msg::Welcome(w)) => w,
        other => panic!("expected WELCOME, got {other:?}"),
    };
    assert_eq!(w.input_seq, before, "the refused jump moved the counter");
    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"alive\r".to_vec(),
    });
    c.wait_output("got:alive", T);
}

/// acs-ovq: an empty identity is unknown, not a name. It used to
/// short-circuit the takeover comparison, so a client that simply left
/// ACS_IDENTITY unset disabled the question for everybody: while it was
/// attached, anyone took the session silently.
#[test]
fn an_empty_identity_does_not_disable_the_takeover_question() {
    let t = TempDir::new();
    // The attached client names nobody.
    let (mut anon, _) = start(t.path(), "e", &[&sh_c("echo armed; sleep 1000")], "");
    anon.wait_output("armed", T);

    // Someone else must still be asked.
    let mut b = FrameConn::connect(&sock(t.path(), "e")).unwrap();
    b.send(&Msg::Hello(hello("e", Mode::Attach, "bob@desk")));
    assert!(
        matches!(b.recv_control(T), Some(Msg::Busy { .. })),
        "an unnamed client let the session be taken silently"
    );

    // And a second nameless client does not count as the same person.
    let mut c = FrameConn::connect(&sock(t.path(), "e")).unwrap();
    c.send(&Msg::Hello(hello("e", Mode::Attach, "")));
    assert!(
        matches!(c.recv_control(T), Some(Msg::Busy { .. })),
        "two unnamed clients were taken for one person"
    );
}

/// acs-ovq: the shared-account model draws no boundary, which is a fair
/// trade — but it left no record either. Every attach, takeover and kill
/// is now written beside the socket, whatever the debug logging is set to.
#[test]
fn every_attach_takeover_and_kill_leaves_a_trace() {
    let t = TempDir::new();
    let trail = t.path().join("tr.log");
    let (mut alice, _) = start(
        t.path(),
        "tr",
        &[&sh_c("echo armed; sleep 1000")],
        "alice@laptop",
    );
    alice.wait_output("armed", T);

    // Refused, then agreed.
    let mut bob = FrameConn::connect(&sock(t.path(), "tr")).unwrap();
    bob.send(&Msg::Hello(hello("tr", Mode::Attach, "bob@desk")));
    assert!(matches!(bob.recv_control(T), Some(Msg::Busy { .. })));
    let mut h = hello("tr", Mode::Attach, "bob@desk");
    h.force = true;
    bob.send(&Msg::Hello(h));
    assert!(matches!(bob.recv_control(T), Some(Msg::Welcome(_))));
    bob.send(&Msg::Kill {
        identity: "bob@desk".into(),
        force: true,
    });
    let _ = wait_exit(&mut bob);

    let text = std::fs::read_to_string(&trail).expect("a trail beside the socket");
    for want in [
        "create identity=alice@laptop",
        "attach-refused identity=bob@desk",
        "takeover identity=bob@desk",
        "kill identity=bob@desk",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    // It names the kernel's view of who they are, not only their claim.
    assert!(
        text.contains(&format!("uid={}", acs::sys::getuid())),
        "{text}"
    );
    // Readable only by its owner.
    let mode = std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(&trail).unwrap());
    assert_eq!(mode & 0o077, 0, "the trail is readable by others: {mode:o}");
}

/// acs-aps: a session outlives the ssh login that made it, and everyone
/// who attaches later used to inherit that login's environment — including
/// SSH_AUTH_SOCK, so a second person's shell signed with the creator's
/// forwarded agent. None of it can be kept true for a shell with many
/// attachers over time, so none of it is passed on.
#[test]
fn the_session_shell_does_not_inherit_the_creating_logins_environment() {
    let t = TempDir::new();
    let env = [
        ("SSH_AUTH_SOCK", "/tmp/alices-agent"),
        ("SSH_CONNECTION", "10.0.0.1 51000 10.0.0.2 22"),
        ("SSH_CLIENT", "10.0.0.1 51000 22"),
        ("SSH_TTY", "/dev/pts/9"),
        ("DISPLAY", ":12"),
        ("XAUTHORITY", "/home/alice/.Xauthority"),
        ("KRB5CCNAME", "FILE:/tmp/krb5cc_alice"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1/bus"),
        ("XDG_SESSION_ID", "7"),
        ("SSH_AGENT_PID", "4242"),
    ];
    let (mut c, w) = start_env(
        t.path(),
        "env",
        &[&sh_c(
            "echo armed; while read l; do eval \"printf 'got:%s\\\\n' \\\"\\$$l\\\"\"; done",
        )],
        "me",
        &env,
    );
    c.wait_output("armed", T);
    // One frame carrying every name (acs-dvkg). Ten frames each sent at
    // seq 0 overlap one another, so the master's input dedupe wrote only
    // the first name and a stray `\r`: the other nine were never asked
    // about, and their asserts passed vacuously.
    let names: String = env.iter().map(|(k, _)| format!("{k}\r")).collect();
    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: names.into_bytes(),
    });
    // The shell prints one `got:` line per name, in order. Wait for all ten
    // to be complete — not for the first and a settle — then every one must
    // be empty.
    let lines = |out: &[u8]| -> Vec<String> {
        String::from_utf8_lossy(out)
            .split("got:")
            .skip(1)
            .filter_map(|rest| {
                rest.find('\n')
                    .map(|end| rest[..end].trim_end().to_string())
            })
            .collect()
    };
    let deadline = Instant::now() + T;
    while lines(&c.output).len() < env.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(
            c.recv(left).is_some() || Instant::now() < deadline,
            "timed out waiting for {} got: lines; got {:?}",
            env.len(),
            String::from_utf8_lossy(&c.output)
        );
    }
    let got = lines(&c.output);
    assert_eq!(got.len(), env.len(), "{got:?}");
    for ((k, _), value) in env.iter().zip(&got) {
        assert_eq!(value, "", "{k} survived into the session: {got:?}");
    }

    // What a session does need is still there.
    let mut d = FrameConn::connect(&sock(t.path(), "env")).unwrap();
    d.send(&Msg::Hello(hello("env", Mode::Attach, "me")));
    let w = match d.recv_control(T) {
        Some(Msg::Welcome(w)) => w,
        other => panic!("expected WELCOME, got {other:?}"),
    };
    d.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"ACS_SESSION\r".to_vec(),
    });
    d.wait_output("got:env", T);
}

/// acs-hjk: the socket used to be created at 0777 masked by whatever umask
/// the master inherited, leaving the 0700 directory and the peer-uid check
/// as the only controls. It is created 0600 now, so a permissive umask
/// does not leave the peer check standing on its own.
#[test]
fn the_socket_is_created_private_whatever_the_umask() {
    let t = TempDir::new();
    // Under the ordinary umask of 022 an unguarded bind gives 0755.
    let (mut c, _) = start(t.path(), "priv", &[&sh_c("echo armed; sleep 1000")], "me");
    c.wait_output("armed", T);
    let mode =
        std::os::unix::fs::MetadataExt::mode(&std::fs::metadata(sock(t.path(), "priv")).unwrap());
    assert_eq!(
        mode & 0o777,
        0o600,
        "the socket is {:o}, not 0600",
        mode & 0o777
    );
}

/// Regression (acs-3anc): a connection that never sends a HELLO used to
/// stay Pending for good, and since the "nobody is coming" exit waits for
/// no connections, it kept a childless master — and its line in `acs list`
/// — alive indefinitely. It is dropped once its first message is overdue,
/// and the master then exits.
#[test]
fn a_silent_connection_does_not_keep_a_childless_master_alive() {
    let t = TempDir::new();
    acs::master::spawn_with_env(
        &exe(),
        t.path(),
        "mute",
        &[
            ("ACS_MASTER_HELLO_MS", "300"),
            ("ACS_MASTER_ORPHAN_MS", "500"),
        ],
    )
    .unwrap();
    let mut s = std::os::unix::net::UnixStream::connect(sock(t.path(), "mute")).unwrap();
    s.set_read_timeout(Some(T)).unwrap();
    // Say nothing, and keep the connection open: the master hangs up.
    let mut buf = [0u8; 64];
    let n = std::io::Read::read(&mut s, &mut buf).expect("the master hung up in time");
    assert_eq!(n, 0, "the master sent something to a silent connection");
    wait_gone(&sock(t.path(), "mute"));
}

/// The HELLO deadline (acs-3anc) is for a connection that has said
/// nothing: one answered BUSY stays pending while its user decides.
#[test]
fn a_client_answered_busy_may_take_its_time() {
    let t = TempDir::new();
    let (_a, _) = start_env(
        t.path(),
        "slow",
        &[&sh_c("sleep 30")],
        "me@one",
        &[("ACS_MASTER_HELLO_MS", "200")],
    );
    let (mut b, m) = attach(t.path(), "slow", "alice@two", None);
    assert!(matches!(m, Msg::Busy { .. }), "{m:?}");
    std::thread::sleep(Duration::from_millis(800));
    let mut h = hello("slow", Mode::Attach, "alice@two");
    h.force = true;
    b.send(&Msg::Hello(h));
    assert!(matches!(b.recv_control(T), Some(Msg::Welcome(_))));
}

/// The records of a command on pipes, split back into stdout and stderr:
/// each a tag (1 or 2), a `u16` BE length and that many bytes (§5.5).
fn split_records(mut ring: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (mut out, mut err) = (Vec::new(), Vec::new());
    while let [tag, hi, lo, rest @ ..] = ring {
        let n = u16::from_be_bytes([*hi, *lo]) as usize;
        match tag {
            1 => out.extend_from_slice(&rest[..n]),
            2 => err.extend_from_slice(&rest[..n]),
            t => panic!("record tag {t}"),
        }
        ring = &rest[n..];
    }
    assert!(ring.is_empty(), "a record cut short");
    (out, err)
}

/// acs-182f, DESIGN §5.5: a command on pipes. Its stdin ends at the empty
/// INPUT; its stdout and stderr come as records in the one ring; output
/// nobody has acknowledged is kept although nobody is attached — five
/// times the ring's size, so a ring that wrapped would show as a gap —
/// EXIT comes after the last of it, and the session ends at the DETACH
/// that says the EXIT arrived.
#[test]
fn a_command_on_pipes_keeps_unacknowledged_output_and_ends_on_detach() {
    let dir = TempDir::new();
    let name = "p";
    acs::master::spawn_with_env(&exe(), dir.path(), name, &[("ACS_RING", "4096")]).unwrap();
    let mut c = FrameConn::connect(&sock(dir.path(), name)).unwrap();
    let mut h = acs::testutil::hello_running(
        name,
        "me",
        &["cat; echo err >&2; head -c 20000 /dev/zero; exit 3"],
    );
    h.pipe = true;
    let w = c.greet(h);
    c.send(&Msg::Input {
        seq: 0,
        bytes: b"in\n".to_vec(),
    });
    c.send(&Msg::Input {
        seq: 3,
        bytes: vec![],
    });
    // Gone without a word, having acknowledged nothing.
    drop(c);
    let mut c = FrameConn::connect(&sock(dir.path(), name)).unwrap();
    let mut h = hello(name, Mode::Attach, "me");
    h.pipe = true;
    h.resume = Some(Resume {
        instance: w.instance,
        offset: 0,
    });
    c.send(&Msg::Hello(h));
    let m = c.recv(T);
    let Some(Msg::Welcome(w2)) = m else {
        panic!("{m:?}")
    };
    assert_eq!(w2.kind, AttachKind::Resumed, "the ring kept it all");
    // A terminal client's HELLO is refused: the stream is records.
    let (_, refused) = attach(dir.path(), name, "me", None);
    assert!(
        matches!(&refused, Msg::Error { message, .. } if message.contains("runs without a terminal")),
        "{refused:?}"
    );
    let status = loop {
        match c.recv(T).expect("the session's output") {
            Msg::Data { offset, bytes } => {
                c.send(&Msg::Ack {
                    seq: offset + bytes.len() as u64,
                });
            }
            Msg::Exit { status } => break status,
            _ => {}
        }
    };
    assert_eq!(status >> 8, 3, "the command's status");
    let (out, err) = split_records(&c.output);
    let mut want = b"in\n".to_vec();
    want.extend(std::iter::repeat(0).take(20000));
    assert!(out == want, "stdout: {} bytes", out.len());
    assert_eq!(err, b"err\n");
    assert!(sock(dir.path(), name).exists(), "it waits for the DETACH");
    c.send(&Msg::Detach);
    assert!(c.closed(T), "the master ends at the DETACH");
    assert!(!sock(dir.path(), name).exists());
}

/// Create session `name` running `command` on pipes, with the master's
/// environment `env`, its stdin already at its end.
fn start_piped(
    dir: &Path,
    name: &str,
    command: &str,
    env: &[(&str, &str)],
) -> (FrameConn, Welcome) {
    acs::master::spawn_with_env(&exe(), dir, name, env).unwrap();
    let mut c = FrameConn::connect(&sock(dir, name)).unwrap();
    let mut h = acs::testutil::hello_running(name, "me", &[command]);
    h.pipe = true;
    let w = c.greet(h);
    c.send(&Msg::Input {
        seq: 0,
        bytes: vec![],
    });
    (c, w)
}

/// acs-f1sp, DESIGN §5.5: a command on pipes that has ended, whose client
/// took its EXIT and was then killed before its DETACH, is not kept for
/// ever: with nobody attached the master ends `ACS_PIPE_UNCLAIMED_MS`
/// later — and not at once, since a returning client would still be sent
/// the EXIT again.
#[test]
fn an_ended_command_on_pipes_nobody_comes_back_for_ends_after_its_bound() {
    let dir = TempDir::new();
    let path = sock(dir.path(), "u");
    let (mut c, _) = start_piped(
        dir.path(),
        "u",
        "echo hi",
        &[("ACS_PIPE_UNCLAIMED_MS", "1500")],
    );
    assert_eq!(wait_exit(&mut c), 0);
    // Killed between the EXIT and the DETACH.
    drop(c);
    let gone_at = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    assert!(path.exists(), "it ended before its bound");
    wait_gone(&path);
    assert!(
        gone_at.elapsed() >= Duration::from_millis(1400),
        "{:?}",
        gone_at.elapsed()
    );
}

/// acs-f1sp: the bound runs only once nobody is attached and the command
/// has ended. A client that has its EXIT and stays keeps the session; a
/// command whose output fills the ring while nobody is attached has not
/// ended, so it waits — and its client, back after the bound, collects
/// every byte.
#[test]
fn the_unclaimed_bound_spares_an_attached_client_and_output_still_to_come() {
    let dir = TempDir::new();
    let env = [("ACS_PIPE_UNCLAIMED_MS", "200"), ("ACS_RING", "4096")];
    let (mut c, _) = start_piped(dir.path(), "a", "echo hi", &env);
    assert_eq!(wait_exit(&mut c), 0);
    std::thread::sleep(Duration::from_millis(800));
    assert!(sock(dir.path(), "a").exists(), "ended under its client");
    c.send(&Msg::Detach);
    assert!(c.closed(T), "the master ends at the DETACH");

    let (c, w) = start_piped(dir.path(), "b", "head -c 20000 /dev/zero", &env);
    // Gone having acknowledged nothing: the command blocks on a full ring.
    drop(c);
    std::thread::sleep(Duration::from_millis(800));
    assert!(sock(dir.path(), "b").exists(), "ended with output unsent");
    let mut c = FrameConn::connect(&sock(dir.path(), "b")).unwrap();
    let mut h = hello("b", Mode::Attach, "me");
    h.pipe = true;
    h.resume = Some(Resume {
        instance: w.instance,
        offset: 0,
    });
    assert_eq!(c.greet(h).kind, AttachKind::Resumed);
    loop {
        match c.recv(T).expect("the session's output") {
            Msg::Data { offset, bytes } => c.send(&Msg::Ack {
                seq: offset + bytes.len() as u64,
            }),
            Msg::Exit { status } => break assert_eq!(status, 0),
            _ => {}
        }
    }
    assert_eq!(split_records(&c.output).0.len(), 20000);
    c.send(&Msg::Detach);
    assert!(c.closed(T));
}

/// acs-f1sp: once its session has ended, a piped command's client resuming
/// it is told there is no session — also when a later session took the
/// freed name, which it neither attaches nor takes over.
#[test]
fn a_piped_resume_of_an_ended_session_is_no_session_even_under_a_reused_name() {
    let dir = TempDir::new();
    let env = [("ACS_PIPE_UNCLAIMED_MS", "100")];
    let (mut c, old) = start_piped(dir.path(), "n", "echo hi", &env);
    wait_exit(&mut c);
    drop(c);
    wait_gone(&sock(dir.path(), "n"));
    let (mut later, _) = start_piped(dir.path(), "n", "sleep 30", &env);
    let mut c = FrameConn::connect(&sock(dir.path(), "n")).unwrap();
    let mut h = hello("n", Mode::Attach, "me");
    h.pipe = true;
    h.resume = Some(Resume {
        instance: old.instance,
        offset: 0,
    });
    c.send(&Msg::Hello(h));
    let m = c.recv_control(T);
    assert!(
        matches!(&m, Some(Msg::Error { code, .. }) if *code == acs::proto::err::NO_SESSION),
        "{m:?}"
    );
    // The later session's own client was not taken over.
    assert!(later.recv_control(Duration::from_millis(300)).is_none());
}

/// IDLE counts only typing: a command that keeps printing — an agent's TUI
/// redrawing in a detached session — and a client attaching leave it
/// running, so a session nobody types into never reads as in use; a
/// keystroke resets it. Regression: output reset it, and detached sessions
/// running an agent showed `0s` in the menu as if someone were there.
#[test]
fn idle_counts_only_typing() {
    let t = TempDir::new();
    let (mut c, w) = start(
        t.path(),
        "busy",
        &[&sh_c("while :; do echo tick; sleep 0.1; done")],
        "me@here",
    );
    c.wait_output("tick", T);
    drop(c);
    let status = || acs::testutil::session_status(&sock(t.path(), "busy")).unwrap();
    wait_until(
        T,
        || status().idle_secs >= 2,
        || {
            format!(
                "idle stayed at {}s while only output came",
                status().idle_secs
            )
        },
    );
    assert!(!status().attached);

    let (mut c, m) = attach(t.path(), "busy", "me@here", None);
    assert!(matches!(m, Msg::Welcome(_)), "{m:?}");
    let s = status();
    assert!(s.attached);
    assert!(s.idle_secs >= 2, "an attach reset idle to {}s", s.idle_secs);

    c.send(&Msg::Input {
        seq: w.input_seq,
        bytes: b"x".to_vec(),
    });
    wait_until(
        T,
        || status().idle_secs == 0,
        || format!("typing left idle at {}s", status().idle_secs),
    );
}
