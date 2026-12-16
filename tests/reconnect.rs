//! Surviving network interruptions (acs-5v9.16, DESIGN §5.2–§5.4): the link
//! is cut or frozen under a running program and the client resumes without
//! losing or repeating a byte.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use common::*;

/// The dead interval `frozen_link_is_declared_dead_and_replaced` runs with,
/// in place of `FAST`'s: long enough that the bound it reads against has
/// room, and the only test here that waits out a whole one.
const DEAD: Duration = Duration::from_secs(4);

fn start(remote: &Remote, session: &str, cmd: &str, env: &[(&str, &str)]) -> Client {
    Client::start_env(remote, &["devbox", session, "--", &sh_c(cmd)], env)
}

// `numbers`, `assert_consecutive` and `last_number` live in tests/common:
// tests/e2e_ssh.rs reads the same ticker and had a copy of them.

/// A program that prints 2001 bytes at a time after `prologue`, and ticks
/// a file on the remote's own filesystem for each frame, so a test can
/// count what it has printed **while nobody is attached**. [`RING_FRAMES`]
/// of them overwrite a 4 KiB ring several times over.
fn framer(ticks: &Path, prologue: &str) -> String {
    format!(
        "{prologue}; while true; do head -c 2000 /dev/zero | tr '\\0' y; \
         echo; printf . >> '{}'; sleep 0.01; done",
        ticks.display()
    )
}

/// Frames printed so far by [`framer`]: one byte in the tick file each.
/// The client's terminal cannot answer this — the frames that matter are
/// the ones produced while the link is down — so the remote's filesystem
/// does.
fn frames(ticks: &Path) -> u64 {
    std::fs::metadata(ticks).map(|m| m.len()).unwrap_or(0)
}

/// Wait until the program has printed `more` frames than it had at `base`.
///
/// **This is what replaced a backoff a test had to fit inside** (acs-ryz).
/// The ring tests used to give the client a 700 ms wait and hope the host
/// scheduled the program often enough inside it to overwrite four
/// kilobytes; on a busy machine it did not, the resume was lossless after
/// all, and the gap the test is named for never happened. Now the redial
/// is held (acs-o8h) until the program says it has written ten kilobytes
/// into a four kilobyte ring, so the overwrite is a fact before the client
/// is let back and a stalled host only makes the test slower.
fn wait_frames(ticks: &Path, base: u64, more: u64) {
    wait_until(
        T,
        || frames(ticks) >= base + more,
        || {
            format!(
                "{} frames, waiting for {more} more than the {base} there were",
                frames(ticks),
            )
        },
    );
}

/// Frames of 2001 bytes to overwrite `ACS_RING` at 4096 — ten kilobytes
/// into four, so the offset the client would have resumed from is gone
/// several times over rather than only just.
const RING_FRAMES: u64 = 5;

/// acs-iyq: the first redial after a drop waits for nothing, so a momentary
/// drop costs the dial and no more.
///
/// The backoff is four times `T` — longer than every deadline in the suite, as
/// acs-7wu left it — so a client that waited even its *first* step could not
/// be back inside `T` however fast the machine is. Nothing here is timed:
/// resuming at all is the assertion, and the clock it is read against is the
/// helper's own deadline (acs-o8h).
#[test]
fn the_first_redial_after_a_drop_does_not_wait() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "now",
        TICKER,
        &[("ACS_BACKOFF_MS", ms(OUTLAST_TWO_WAITS).as_str())],
    );
    c.wait_for("#20#", T);
    remote.cut_link();
    c.wait_resumed();
    let target = last_number(&c) + 20;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
    // The status line still says what happened — it is what the resume
    // repaints over — but it names no wait, because there was none.
    let text = c.text();
    assert!(text.contains("reconnecting now"), "{text:?}");
    assert!(!text.contains("reconnecting in"), "{text:?}");
}

#[test]
fn cut_link_mid_stream_resumes_without_loss() {
    let remote = Remote::installed();
    let mut c = start(&remote, "cut", TICKER, FAST);
    c.wait_for("#20#", T);
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    let target = last_number(&c) + 100;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
    assert!(c.text().contains("reconnecting"), "status line shown");
}

/// Regression (acs-ode): under steady output the client hears the master
/// and never pings on its own, so only its PONG to the master's PING keeps
/// the master from giving it up.
///
/// What is waited for is the answers, not a stretch of wall clock with the
/// link still standing (acs-o6x). The old shape slept past a few of the
/// master's ping intervals and then counted connections, which asks the
/// host as much as it asks acs: descheduling either process for longer
/// than `ACS_DEAD_MS` — 800 ms here — is a dropped link and a red gate for
/// a client that was never at fault, and on a busy laptop that happens.
/// The master's count restarts with each connection, so eight answers in a
/// row are eight liveness rounds *one* link came through: a client that
/// stops answering never gets there (nothing is logged at all), nor does a
/// master that stops counting the answers as having heard it — it gives
/// the link up after three. A host that stalls only makes it take longer.
#[test]
fn a_client_busy_with_output_answers_the_masters_ping() {
    let remote = Remote::installed();
    remote.log_master();
    let mut c = start(&remote, "busy", TICKER, FAST);
    c.wait_for("#20#", T);
    c.wait_until(
        "the client has answered eight of the master's pings on one link",
        |_| remote.master_log().contains("answered ping 8 on this link"),
        T,
    );
}

/// A link that goes quiet without closing is replaced — after the dead
/// interval, not the moment it goes quiet.
///
/// "Not the moment" is a *lower* bound on elapsed time, and a lower bound is
/// the one direction a loaded machine cannot break: starving the client only
/// makes the redial later. What it can break is the anchor. The client's
/// clock runs from the last byte it heard, not from the `SIGSTOP`, so a
/// client that had been starved for most of the interval *before* the freeze
/// declares the link dead almost at once and is right to. So the room
/// between the bound and the interval is what has to be generous (acs-7wu,
/// acs-o8h): the interval is four seconds and the bound one of them, where
/// it used to be 800 ms and 500 — the same statement with ten times the
/// slack. For this to fire without the bug, the client would have to have
/// heard nothing for three seconds while the link was still up, the ticker
/// printing every 10 ms and its own PING going out every 200.
#[test]
fn frozen_link_is_declared_dead_and_replaced() {
    let remote = Remote::installed();
    // The master keeps its own liveness (acs-ode); twice `T` of it, so the
    // one judgement on trial here is the client's.
    remote.remote_env(&[("ACS_DEAD_MS", ms(OUTLAST_ONE_WAIT).as_str())]);
    let mut env: Vec<(String, String)> = FAST
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.push(("ACS_DEAD_MS".to_string(), DEAD.as_millis().to_string()));
    let mut c = start(&remote, "frz", TICKER, &refs(&env));
    c.wait_for("#20#", T);
    let dialled = remote.connections();
    // Freeze the connection: nothing flows, nothing closes.
    let pid = *remote.transport_pids().last().unwrap();
    acs::sys::kill(pid, libc::SIGSTOP).unwrap();
    let t0 = Instant::now();
    remote.wait_more_connections(dialled, 1, T);
    assert!(t0.elapsed() >= DEAD / 4, "declared dead too early");
    let _ = acs::sys::kill(pid, libc::SIGKILL);
    let target = last_number(&c) + 100;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
}

#[test]
fn input_sent_around_a_drop_arrives_exactly_once() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "once",
        "echo ready; while read l; do echo got:$l; done",
        FAST,
    );
    c.wait_for("ready", T);
    c.send(b"hello\r");
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    c.wait_resumed();
    c.send(b"after\r");
    // The resume's Ctrl-L comes first (DESIGN §5.2).
    c.wait_for("got:\x0cafter", T);
    let text = c.text();
    assert_eq!(text.matches("got:hello").count(), 1, "{text}");
}

#[test]
fn no_reconnect_exits_on_a_drop() {
    let remote = Remote::installed();
    // No short dead-link timeout: the cut is seen at once, and on a loaded
    // machine a short one could end the first connection before it is up.
    let mut c = Client::start_env(
        &remote,
        &[
            "devbox",
            "nr",
            "--no-reconnect",
            "--",
            &sh_c("echo up; sleep 30"),
        ],
        &[],
    );
    c.wait_for("up", T);
    remote.cut_link();
    assert_eq!(c.wait(T), 255);
    c.wait_for(
        "connection lost — the session keeps running; reattach with: acs devbox nr",
        T,
    );
    assert!(c.echo_on());
    assert!(remote.session_exists("nr"));
}

/// Regression (acs-rsn5): a first connection that passes the marker and
/// then ends before any WELCOME has no session to keep running, and with
/// `--new` no name to reattach to — it says so, and exits as a failed dial
/// does (255).
#[test]
fn a_link_lost_before_the_welcome_claims_no_session() {
    let remote = Remote::new();
    let ready = remote.root.path().join("ready");
    std::fs::write(&ready, acs::proto::ready_line()).unwrap();
    let script = remote.root.path().join("ready-then-eof.sh");
    write_executable(&script, format!("#!/bin/sh\ncat '{}'\n", ready.display()));
    let script = script.display().to_string();
    for session in [&["nw"][..], &["--new"]] {
        let mut args = vec!["--transport-cmd", &script, "devbox"];
        args.extend_from_slice(session);
        args.extend_from_slice(&["--", "/bin/sh -c 'sleep 30'"]);
        let mut c = Client::spawn(&exe(), &args, FAST);
        assert_eq!(c.wait(T), 255, "{session:?}: {}", c.text());
        c.wait_for("connection to devbox lost before the session started", T);
        assert!(!c.text().contains("keeps running"), "{}", c.text());
        assert!(!c.text().contains("reattach"), "{}", c.text());
    }
}

/// Regression (acs-7k7): a terminal that stops reading for longer than the
/// dead interval is not a lost link. The client blocks writing to stdout
/// meanwhile, and judged liveness by what it had decoded before the block
/// rather than by the bytes waiting in the pipe.
///
/// **The stall is proven, not assumed** (acs-io8c). How much a terminal
/// holds before a write blocks is the pty's business — about 1 KiB on a
/// macOS raw pty, about 20 KiB on Linux — and the 2.4 s pause this test used
/// to sleep blocked the client on the first and never on the second. So the
/// pause is not a duration: it lasts until the client is seen to have been
/// stuck for three dead intervals (`STUCK`). The probe is a resize. The
/// client handles `SIGWINCH` in its poll loop and passes it on as a RESIZE,
/// which the program reports with `stty size`; a client blocked in
/// `write_output` does neither, since the write is retried across the
/// signal. So while the terminal is paused the test resizes and watches: a
/// size the program reports means the client is still keeping up — the
/// trickle has not filled the terminal yet — and the next probe asks for a
/// new one; a size still unreported `STUCK` after it was asked for is a
/// client that sat in a write that long, whatever the pty holds. A starved
/// host only makes the pause longer.
///
/// The trickle is one write of 1000 bytes per loop and no newline, so a
/// frame reaches the client as one DATA in one read, and the write that
/// blocks leaves nothing behind it to decode — the shape acs-7k7 fired on:
/// the first `tick` after the unblocking write, with the bytes read during
/// the stall not yet decoded. At some 20 KiB/s it fills a Linux pty in about
/// a second.
///
/// The settle is an event, not a sleep (acs-7wu): the session prints
/// `RESUMED` only once the flag file is there, and the flag is written after
/// the terminal drains again, so those bytes were produced after the stall
/// and carried across the same link. Seeing them is the client saying it
/// read the host after the write unblocked and lived. Waiting for output
/// alone would not do — on unpause the buffered `y`s arrive whether the link
/// was kept or dropped and redialled.
#[test]
fn a_stalled_terminal_is_not_a_dead_link() {
    /// Three times `FAST`'s `ACS_DEAD_MS`.
    const STUCK: Duration = Duration::from_millis(2400);
    let remote = Remote::installed();
    // The master keeps its client for twice `T` (it has its own liveness,
    // acs-ode); this is about the client's judgement of the master.
    remote.remote_env(&[
        ("ACS_DEAD_MS", ms(OUTLAST_ONE_WAIT).as_str()),
        ("ACS_PING_MS", ms(OUTLAST_ONE_WAIT / 3).as_str()),
    ]);
    let go = remote.root.path().join("go");
    let size = remote.root.path().join("size");
    let mut c = start(
        &remote,
        "stall",
        // Renamed into place, so a read never sees half a size.
        &format!(
            "echo up; while true; do head -c 1000 /dev/zero | tr '\\0' y; \
             stty size > '{size}.new' && mv '{size}.new' '{size}'; \
             [ -f '{go}' ] && printf RESUMED; sleep 0.02; done",
            size = size.display(),
            go = go.display()
        ),
        FAST,
    );
    c.wait_for("up", T);
    let reported = || std::fs::read_to_string(&size).unwrap_or_default();
    c.wait_until(
        "the program reports its size",
        |_| reported() == "24 80\n",
        T,
    );
    // Counted from here, not from one: a remote that has to install acs
    // first spends a connection or two before the session (acs-cu8), and
    // what this test is about is whether the stall costs one *more*.
    let dialled = remote.connections();
    c.set_paused(true);
    let cols = std::cell::Cell::new(80);
    let want = poll(
        T,
        || {
            cols.set(cols.get() + 1);
            let want = format!("24 {}\n", cols.get());
            c.resize(cols.get(), 24);
            let asked = Instant::now();
            while reported() != want && asked.elapsed() < STUCK {
                std::thread::sleep(Duration::from_millis(10));
            }
            (reported() != want).then_some(want)
        },
        || {
            format!(
                "the client never blocked on the paused terminal: {} resizes got through",
                cols.get() - 80
            )
        },
    );
    c.set_paused(false);
    // The resize the blocked client sat on goes through once its write
    // does: it was stuck, not lost.
    c.wait_until(
        "the last resize reaches the program",
        |_| reported() == want,
        T,
    );
    // Only now, so every RESUMED is output made after the stall.
    std::fs::write(&go, "").unwrap();
    c.wait_for("RESUMED", T);
    assert_eq!(remote.connections(), dialled, "the link was given up on");
    assert!(!c.text().contains("reconnecting"), "{}", c.text());
}

/// The detach key is honoured during the offline wait, rather than noticed
/// when the wait expires — which is what the elapsed bound distinguishes, so
/// it stays a bound on elapsed time (acs-7wu).
///
/// What changed is the room it has: four times `T` of backoff against the
/// suite's own `T`, where it was 20 s against 5 s. The same statement — an
/// exit a quarter of the way into the wait cannot be the wait ending — with
/// six times the slack. `T` rather than a number of its own is the point:
/// the backoff now outlasts every deadline in the suite, so a detach that
/// waited for it is caught by the `c.wait(T)` above as well, and this bound
/// is the one thing in the test that cannot be starved past first. acs-o8h
/// made the same move in `the_escape_window_is_the_same_offline`.
#[test]
fn detach_works_while_the_link_is_down() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "dd",
        "echo up; sleep 30",
        &[("ACS_BACKOFF_MS", ms(OUTLAST_TWO_WAITS).as_str())],
    );
    c.wait_for("up", T);
    // The network is down, not merely the link: the free first redial
    // (acs-iyq) is refused, and the client is in its wait once it says so.
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let t0 = Instant::now();
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0);
    assert!(t0.elapsed() < T, "{:?}", t0.elapsed());
    c.wait_for("detached from devbox/dd", T);
    assert!(c.echo_on());
    // The title pushed for the status line was popped again.
    assert!(c.text().contains("\x1b[23;0t"));
}

/// Regression (acs-qty): keys typed while ssh redials (in cooked mode, for
/// its prompts) are dropped, not delivered to the program on WELCOME.
///
/// Nothing here is timed (acs-o8h). The redial is *held* short of the
/// remote command rather than merely made slow, and the key goes in once
/// the client itself says it has left raw mode for the dial — so the key
/// cannot land outside the redial however starved the host is, where the
/// old shape gave it a 1.5 s window it had already spent 300 ms of.
#[test]
fn keys_typed_during_a_redial_are_dropped() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "typed",
        "echo ready; while read l; do echo got:$l; done",
        FAST,
    );
    c.wait_for("ready", T);
    remote.hold_dial();
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    // The redial is under way and stays that way until it is released.
    c.wait_until("the client has left raw mode to redial", |c| c.echo_on(), T);
    c.send(b"typed\r");
    remote.release_dial();
    // The status line goes when the resume's WELCOME arrives.
    c.wait_for("\x1b[23;0t", T);
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    let text = c.text();
    assert!(!text.contains("got:typed"), "{text:?}");
}

/// Regression (acs-qty): a Ctrl-C while ssh redials ends the client with the
/// status line taken away and the title popped.
#[test]
fn ctrl_c_during_a_redial_clears_the_status_line() {
    let remote = Remote::installed();
    let mut c = start(&remote, "cc", "echo ready; sleep 30", FAST);
    c.wait_for("ready", T);
    remote.slow_dial(Some("5"));
    let dialled = remote.connections();
    remote.cut_link();
    c.wait_for("\x1b[22;0t", T);
    remote.wait_more_connections(dialled, 1, T);
    // Ctrl-C is only the interrupt once the client has left raw mode for
    // the dial. Waiting for that rather than sleeping on it: 300 ms is
    // plenty on an idle machine and not always enough on a loaded one
    // (acs-kip).
    c.wait_until("the client is in cooked mode", |c| c.echo_on(), T);
    c.send(b"\x03");
    c.wait(T);
    let text = c.text();
    let tail = &text[text.rfind("\x1b[22;0t").unwrap()..];
    assert!(tail.contains("\x1b[23;0t"), "title not popped: {tail:?}");
    assert!(c.echo_on());
}

/// acs-8ax: the command keys work while a redial is in flight, not only in
/// the wait between dials. The redial is held for good — only the keys can
/// end it — and `x` says it needs the link before `d` detaches.
///
/// The redial timeout is four times `T`, longer than every deadline in the
/// suite: a client that only read the keys once the dial gave up — which
/// is what it did, the cooked terminal handing them over late — cannot
/// pass inside `T`.
#[test]
fn detach_works_during_a_redial() {
    let remote = Remote::installed();
    let redial = ms(OUTLAST_TWO_WAITS);
    let mut env = FAST.to_vec();
    env.push(("ACS_REDIAL_TIMEOUT_MS", &redial));
    let mut c = start(&remote, "dr", "echo up; sleep 30", &env);
    c.wait_for("up", T);
    remote.hold_dial();
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    c.wait_until("the client has left raw mode to redial", |c| c.echo_on(), T);
    c.send(&command(b'x'));
    c.wait_for("ending the session needs the connection", T);
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/dr", T);
    assert!(c.echo_on());
    assert!(c.text().contains("\x1b[23;0t"));
}

/// acs-8ax: with the keys live during a redial, ssh still gets the
/// terminal when it asks for a password — the answer reaches it, and
/// neither the screen nor the program sees it (acs-qty).
#[test]
fn a_password_prompt_during_a_redial_gets_the_terminal() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "pw",
        "echo ready; while read l; do echo got:$l; done",
        FAST,
    );
    c.wait_for("ready", T);
    let answer = remote.prompt_on_next_dial();
    remote.cut_link();
    c.wait_for("Password: ", T);
    c.send(b"hunter2\r");
    c.wait_for("\x1b[23;0t", T);
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    let text = c.text();
    assert!(!text.contains("hunter2"), "{text:?}");
}

/// Regression (acs-u904): a redial's deadline no longer runs out under a
/// prompt. It was counted from ssh's spawn even after ssh took the terminal,
/// so a password typed slower than the redial timeout was killed with ssh,
/// and the dial made again. The answer here takes three times that timeout;
/// from the hand-off the prompt has the first connection's window, so the
/// one dial goes through with it.
#[test]
fn a_slow_answer_at_a_redial_prompt_is_not_cut_off() {
    let remote = Remote::installed();
    let mut env = FAST.to_vec();
    env.push(("ACS_REDIAL_TIMEOUT_MS", "300"));
    let mut c = start(
        &remote,
        "sp",
        "echo ready; while read l; do echo got:$l; done",
        &env,
    );
    c.wait_for("ready", T);
    let answer = remote.prompt_on_next_dial();
    let dialled = remote.connections();
    remote.cut_link();
    c.wait_for("Password: ", T);
    // The person is slow; the stimulus, so a starved host only lengthens it.
    std::thread::sleep(Duration::from_millis(900));
    c.send(b"hunter2\r");
    c.wait_for("\x1b[23;0t", T);
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    assert_eq!(remote.connections(), dialled + 1, "{}", c.text());
    assert!(!c.text().contains("no answer"), "{}", c.text());
}

/// Regression (acs-9t7p): a redial's prompt does not run under the remote
/// program's input modes. With bracketed paste left on by the program, a
/// password pasted at ssh's prompt arrived wrapped in the paste markers and
/// was refused; the terminal now sees the mode turned off before the prompt
/// and turned on again once the session resumes, without the program
/// having to set it a second time.
#[test]
fn a_redial_prompt_runs_without_the_programs_bracketed_paste() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "bp",
        "printf '\\033[?2004h'; echo ready; while read l; do echo got:$l; done",
        FAST,
    );
    c.wait_for("ready", T);
    let answer = remote.prompt_on_next_dial();
    remote.cut_link();
    c.wait_for("Password: ", T);
    let text = c.text();
    let prompt = text.rfind("Password: ").unwrap();
    let on = text.rfind("\x1b[?2004h").unwrap();
    let before = &text[on..prompt];
    assert!(
        before.contains("\x1b[?2004l"),
        "bracketed paste still on at the prompt: {before:?}"
    );
    c.send(b"hunter2\r");
    let tail = after_the_pop(&mut c);
    let text = c.text();
    let after = &text[text.rfind("Password: ").unwrap()..];
    assert!(
        after.contains("\x1b[?2004h"),
        "bracketed paste not given back: {after:?} / {tail:?}"
    );
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
}

/// Regression (acs-2m14): a redial's prompt is not written into a sequence
/// the program's stream left open. The status line re-opens the program's
/// unfinished CSI after it, so a hand-off that wrote nothing of its own
/// gave ssh a terminal still inside it, and the `P` of `Password: ` was
/// read as the CSI's final byte. The hand-off now ends the sequence, and
/// the resume opens it again for the program's next byte.
#[test]
fn a_redial_prompt_is_not_written_into_an_open_sequence() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "oc",
        "printf 'ready\\033[1;2'; while read l; do echo got:$l; done",
        FAST,
    );
    c.wait_for("ready\x1b[1;2", T);
    let answer = remote.prompt_on_next_dial();
    remote.cut_link();
    c.wait_for("Password: ", T);
    let text = c.text();
    let prompt = text.rfind("Password: ").unwrap();
    let opened = text[..prompt].rfind("\x1b[1;2").unwrap();
    let before = &text[opened..prompt];
    assert!(
        before.contains("\x1b\\"),
        "the prompt went into the open CSI: {before:?}"
    );
    c.send(b"hunter2\r");
    after_the_pop(&mut c);
    let text = c.text();
    let after = &text[text.rfind("Password: ").unwrap()..];
    assert!(
        after.contains("\x1b[1;2"),
        "the program's CSI not opened again: {after:?}"
    );
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
}

/// The text written after the last title pop, once the client has resumed.
fn after_the_pop(c: &mut Client) -> String {
    c.wait_for("\x1b[23;0t", T);
    let text = c.text();
    text[text.rfind("\x1b[23;0t").unwrap()..].to_string()
}

/// Regression (acs-r3m): a terminal without the xterm title stack ignores
/// the pop, so after a reconnect the title the program last set is written
/// again explicitly — straight after `CSI 23;0 t` — rather than leaving
/// "connection lost" up for good.
#[test]
fn a_reconnect_gives_the_program_its_title_back() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "titled",
        "printf '\\033]2;vim main.rs\\007'; echo ready; sleep 30",
        FAST,
    );
    c.wait_for("ready", T);
    remote.cut_link();
    let tail = after_the_pop(&mut c);
    assert!(
        tail.starts_with("\x1b[23;0t\x1b]2;vim main.rs\x07"),
        "title not restored: {tail:?}"
    );
    assert!(!tail.contains("connection lost"), "{tail:?}");
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0);
}

/// acs-r3m: a program that never set a title gets a neutral one back, so
/// the outage text is gone even where the pop does nothing.
#[test]
fn a_reconnect_without_a_program_title_sets_a_neutral_one() {
    let remote = Remote::installed();
    let mut c = start(&remote, "untitled", "echo ready; sleep 30", FAST);
    c.wait_for("ready", T);
    remote.cut_link();
    let tail = after_the_pop(&mut c);
    assert!(
        tail.starts_with("\x1b[23;0t\x1b]2;acs: devbox\x07"),
        "no neutral title: {tail:?}"
    );
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0);
}

#[test]
fn exit_needs_the_link() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "xd",
        "echo up; sleep 30",
        &[("ACS_BACKOFF_MS", "20000")],
    );
    c.wait_for("up", T);
    remote.refuse_one_dial();
    remote.cut_link();
    // The wait, not the free first attempt (acs-iyq): `in 20s` is the
    // second attempt's line, and command keys are only read in the wait.
    c.wait_for("reconnecting in 20s", T);
    c.send(&command(b'x'));
    c.wait_for("ending the session needs the connection", T);
    assert!(c.child.try_wait().unwrap().is_none(), "client must stay");
}

/// The ring is overwritten while the client is away, so the resume cannot
/// be lossless and the screen is cleared for the program to redraw.
///
/// **Nothing here is timed** (acs-ryz). What this needs is an *order* —
/// four kilobytes overwritten before the client is back — and it used to
/// buy that with a 700 ms backoff, a stretch of wall clock the host had to
/// schedule the program inside. A host that did not left the resume
/// lossless, and a test named for a gap passed with no gap in it. The
/// redial is now held short of the remote command (acs-o8h) until the
/// program itself says it has written ten kilobytes, and only then let
/// through.
#[test]
fn output_lost_to_a_small_ring_is_a_gap_and_redraw() {
    let remote = Remote::installed();
    let ticks = remote.root.path().join("frames");
    let mut env = FAST.to_vec();
    env.push(("ACS_RING", "4096"));
    let mut c = start(&remote, "gap", &framer(&ticks, "echo up"), &env);
    c.wait_for("up", T);
    let before = c.output().len();
    remote.hold_dial();
    let dialled = remote.connections();
    remote.cut_link();
    // The redial is under way and stays short of the remote command until
    // it is released, so the program has the ring to itself.
    remote.wait_more_connections(dialled, 1, T);
    wait_frames(&ticks, frames(&ticks), RING_FRAMES);
    remote.release_dial();
    // After reconnecting with an overwritten offset the client clears the
    // screen for the program's redraw.
    wait_until(
        T,
        || {
            c.output()[before..]
                .windows(6)
                .any(|w| w == b"\x1b[H\x1b[J")
        },
        || "no clear after the gap",
    );
}

/// Regression (acs-xk4): the modes a program turned on before a gap are
/// still reset on a later detach — the gap clears the screen, not what the
/// client knows of the terminal.
///
/// The gap is made the same way as in the test above, and for the same
/// reason: held, not timed (acs-ryz).
#[test]
fn modes_on_before_a_gap_are_reset_on_detach() {
    let remote = Remote::installed();
    let ticks = remote.root.path().join("frames");
    let mut env = FAST.to_vec();
    env.push(("ACS_RING", "4096"));
    let mut c = start(
        &remote,
        "gapmodes",
        &framer(
            &ticks,
            "printf '\\033[?1049h\\033[?1000;1006h\\033[?2004hup\\n'",
        ),
        &env,
    );
    c.wait_for("up", T);
    remote.hold_dial();
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    wait_frames(&ticks, frames(&ticks), RING_FRAMES);
    remote.release_dial();
    c.wait_for("\x1b[H\x1b[J", T);
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0);
    let out = c.text();
    let tail = &out[out.rfind("\x1b[H\x1b[J").unwrap()..];
    for reset in ["\x1b[?1000l", "\x1b[?1006l", "\x1b[?2004l", "\x1b[?1049l"] {
        assert!(tail.contains(reset), "missing {reset:?} after the gap");
    }
}

/// Regression (acs-xk4): when the session is another program by the time the
/// client is back, the old program's modes are reset before it is forgotten.
///
/// The first client's wait is four times `T`, and what ends it is the test
/// saying so — a network change (acs-6p8) once the replacement session is
/// in place — rather than the wait running out (acs-ryz). It was three
/// seconds, and everything between the cut and the redial had to happen
/// inside them: a program ending, a second client dialling, starting a
/// session and detaching from it. Under parallel copies of this file with
/// `dd` beside them that failed with `no clear`, because `a` was back
/// before there was anything to be back to.
#[test]
fn modes_of_a_restarted_session_are_reset() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env: Vec<(String, String)> = FAST
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.push(("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS)));
    env.extend(watch.env());
    let mut a = start(
        &remote,
        "restart",
        "printf '\\033[?1049h\\033[?1000;1006hTUI'; sleep 1",
        &refs(&env),
    );
    a.wait_for("TUI", T);
    // The free first redial (acs-iyq) would land while the first program is
    // still running and resume it; refused, it costs nothing and `a` is
    // left in a wait that outlasts every deadline in the suite.
    remote.refuse_one_dial();
    remote.cut_link();
    a.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    // The first program ends while the link is down; another takes its name.
    wait_until(
        T,
        || !remote.session_exists("restart"),
        || "the first program did not end",
    );
    let mut b = start(&remote, "restart", "echo second; sleep 30", &[]);
    b.wait_for("second", T);
    b.send(&command(b'd'));
    assert_eq!(b.wait(T), 0);
    // Only now is `a` let out of its wait: Wi-Fi came back on another
    // network, which is a change and so a redial at once.
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    a.wait_for("the session was restarted", T);
    // The note and the resets with the clear are two writes, so the clear
    // may not be there yet when the note is: wait for it, rather than read
    // the output at once (acs-zqbm). The resets share its write.
    a.wait_for("\x1b[H\x1b[J", T);
    let out = a.text();
    let tail = &out[out.rfind("the session was restarted").unwrap()..];
    let clear = tail.find("\x1b[H\x1b[J").expect("no clear");
    for reset in ["\x1b[?1000l", "\x1b[?1006l", "\x1b[?1049l"] {
        let at = tail
            .find(reset)
            .unwrap_or_else(|| panic!("missing {reset:?}"));
        assert!(at < clear, "{reset:?} after the clear");
    }
}

/// A network change redials out of the offline wait instead of sitting it
/// out — again a statement about elapsed time, and again with four times `T` of
/// backoff against `T` rather than 20 s against 5 s (acs-7wu).
///
/// The change is a real one: the machine is on different networks than it
/// was when the client started, which is what makes the kernel's hint a
/// change rather than a mention (acs-6p8, below).
#[test]
fn a_network_change_redials_at_once() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS))];
    env.extend(watch.env());
    let mut c = start(&remote, "net", TICKER, &refs(&env));
    c.wait_for("#10#", T);
    // The network is down: the free first redial (acs-iyq) is refused, and
    // the four times `T` of backoff behind it are what the watcher then has to
    // cut short for this to mean anything.
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();
    let t0 = Instant::now();
    // Wi-Fi came back on another network: the watcher fires, and this
    // machine's own addresses are not the ones it had, so the client
    // redials now.
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    remote.wait_more_connections(dialled, 1, T);
    assert!(t0.elapsed() < T, "{:?}", t0.elapsed());
    let target = last_number(&c) + 20;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
}

/// Regression (acs-6p8): the kernel *mentioning* the network is not the
/// network changing.
///
/// The watcher used to report every address and interface message as a
/// change, and the first one of a wait was always taken. A laptop emits
/// those the whole time — an unrelated interface appearing, a VPN route
/// churning, an interface flapping while the link's own path is untouched
/// — so a client sitting out an outage redialled over and over, and every
/// key typed at one of those moments was discarded on the `WELCOME` that
/// followed (DESIGN §5.2). That is what made three tests in this file fail
/// together on a cold full-parallel run with four times `T` of backoff
/// configured, and on a real laptop it is the promise of §5.2 broken:
/// `d` typed during an outage does nothing at all.
///
/// Nothing here is timed, and nothing waits for a laptop to roam. The hint
/// goes in before the keys, and the client examines the watcher ahead of
/// stdin in the same pass of its poll — a descriptor stays readable — so
/// the detach cannot overtake the hint however starved the machine is. A
/// wait cut short by it puts the client in a redial, where what was typed
/// is flushed rather than read, and then it never detaches.
#[test]
fn a_hint_that_changed_no_network_does_not_cut_the_wait_short() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS))];
    env.extend(watch.env());
    // The program outlasts `T`, so exiting 0 can only be the detach and
    // not the session ending under a client that redialled and resumed.
    let mut c = start(&remote, "nk", "echo up; sleep 60", &refs(&env));
    c.wait_for("up", T);
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();
    // The kernel says something about the network, and this machine is on
    // exactly the networks it was on: nothing to redial for.
    watch.hint();
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/nk", T);
    assert_eq!(
        remote.connections(),
        dialled,
        "the wait was cut short by a hint that changed nothing: {}",
        c.text()
    );
    // And without `-v` the watcher says nothing at all (acs-4i2): the
    // trace is for a person looking for it, not a line on every hint.
    let text = c.text();
    assert!(!text.contains("network hint"), "{text}");
}

/// acs-ft1: the watcher is polled while the link is *up* too, and what a
/// change buys there is a question, not a redial.
///
/// The dead-link timeout is twice `T` here, so nothing but the network
/// change can end this link inside `T` — and the client's own clock cannot
/// reach it either, which is exactly the laptop-wake case the watcher is
/// for (`sys::now_ms` is monotonic and stops with the machine, so the sleep
/// is not silence anything measured). The connection is frozen rather than
/// cut, as a Wi-Fi switch leaves it: nothing flows and nothing closes, so
/// there is no EOF to notice. `ACS_NETCHECK_MS` is left at its default, so
/// what is on trial is the deadline acs ships with.
#[test]
fn a_network_change_ends_a_frozen_link_without_the_dead_timeout() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), "100".to_string()),
        ("ACS_PING_MS".to_string(), ms(OUTLAST_ONE_WAIT / 3)),
        ("ACS_DEAD_MS".to_string(), ms(OUTLAST_ONE_WAIT)),
    ];
    env.extend(watch.env());
    let mut c = start(&remote, "wake", TICKER, &refs(&env));
    c.wait_for("#20#", T);
    let dialled = remote.connections();
    let pid = *remote.transport_pids().last().unwrap();
    acs::sys::kill(pid, libc::SIGSTOP).unwrap();
    // Woken on another network: the kernel's hint, and addresses that are
    // not the ones this machine had.
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    // Inside `T`, which is half the dead interval: only the change can
    // have ended it.
    remote.wait_more_connections(dialled, 1, T);
    let _ = acs::sys::kill(pid, libc::SIGKILL);
    let target = last_number(&c) + 100;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
}

/// acs-br2: bytes that were **already in flight** when the network moved
/// are not an answer to the question the change asks.
///
/// This is the test above with the race taken out of it. There, the client
/// has usually drained the link by the time the hint arrives, so the PING
/// the change sends is outstanding and the link is dead in
/// `ACS_NETCHECK_MS`. On a loaded machine it has not: the client is off the
/// CPU while the host freezes and the hint goes in, so it wakes with the
/// host's last frames still in the pipe and reads them in the same pass of
/// the poll that sends the PING. Those frames were written *before* the
/// network moved — they are the link's last gasp, not proof it survived —
/// and counting them as the answer left the frozen link standing for the
/// whole `ACS_DEAD_MS`. That is the failure acs-br2 saw twice on a cold
/// full-parallel Linux run, and never on an idle laptop.
///
/// Nothing here is timed. `SIGSTOP` on the client *is* the starved
/// machine, applied on purpose rather than waited for, and the host is
/// frozen before the hint so it can answer nothing after it: inside `T`,
/// against twice `T` of `ACS_DEAD_MS`, only the change can end this link.
///
/// Two things make the order the scheduler's business rather than luck.
/// The host is held at a gate of its own until the client has been
/// stopped, so the link is empty at that moment and the client is sitting
/// in its poll — there is no readiness left over from before the stop for
/// it to drain the pipe with on the way past. And what it prints
/// afterwards is counted on the remote's own filesystem (the client's
/// terminal cannot say what arrived while it was stopped), fifty lines of
/// it rather than a handful: what the program has printed is not yet what
/// has reached the client's pipe — the master and the proxy are two hops
/// in between, each with a buffer — and with five the freeze landed before
/// the hops had caught up about one run in five, leaving the pipe empty
/// and the bug unprovoked.
#[test]
fn bytes_in_flight_when_the_network_moved_do_not_answer_the_netcheck() {
    let remote = Remote::installed();
    // The master keeps a client that is not reading (it has its own
    // liveness, acs-ode); this is about the client's judgement of the host.
    remote.remote_env(&[
        ("ACS_DEAD_MS", ms(OUTLAST_ONE_WAIT).as_str()),
        ("ACS_PING_MS", ms(OUTLAST_ONE_WAIT / 3).as_str()),
    ]);
    let ticks = remote.root.path().join("ticks");
    let gate = remote.root.path().join("gate");
    make_fifo(&gate);
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), "100".to_string()),
        ("ACS_PING_MS".to_string(), ms(OUTLAST_ONE_WAIT / 3)),
        ("ACS_DEAD_MS".to_string(), ms(OUTLAST_ONE_WAIT)),
    ];
    env.extend(watch.env());
    // The ticker of the test above, tapping the remote's own filesystem for
    // each line, and holding at `gate` after the twentieth: the client is
    // stopped for part of this, so its terminal cannot say what the host
    // has printed.
    let cmd = format!(
        "i=0; while true; do i=$((i+1)); printf '#%d#\\n' $i; printf . >> '{ticks}'; \
         [ $i = 20 ] && head -c 1 '{gate}' > /dev/null; sleep 0.01; done",
        ticks = ticks.display(),
        gate = gate.display(),
    );
    let mut c = start(&remote, "flight", &cmd, &refs(&env));
    // The twentieth line is on the terminal, so the client has read
    // everything there was and the host is waiting at the gate: nothing is
    // in flight, and the client is in its poll with nothing to do.
    c.wait_for("#20#", T);
    let dialled = remote.connections();
    let pid = *remote.transport_pids().last().unwrap();
    let client = c.pid();
    acs::sys::kill(client, libc::SIGSTOP).unwrap();
    // Only now the host goes on printing, into a client that cannot read,
    // until enough of it is in the link on the remote's own evidence.
    let base = frames(&ticks);
    release_fifo(&gate);
    wait_frames(&ticks, base, 50);
    // And only now the link freezes and the machine wakes on another
    // network, so the client comes back to both at once.
    acs::sys::kill(pid, libc::SIGSTOP).unwrap();
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    acs::sys::kill(client, libc::SIGCONT).unwrap();
    remote.wait_more_connections(dialled, 1, T);
    let _ = acs::sys::kill(pid, libc::SIGKILL);
    let target = last_number(&c) + 100;
    c.wait_for(&format!("#{target}#"), T);
    assert_consecutive(&c.text());
}

/// acs-spd: a terminal that stalls **after** a network change was asked
/// about does not cost a redial. The `PONG` that answers the question sits
/// in the pipe behind output the client cannot write, and the time spent
/// blocked on the terminal is not counted against `ACS_NETCHECK_MS` — the
/// link was not slow, the terminal was. The mirror of acs-7k7 for the
/// netcheck's deadline, and the case acs-br2's "only the `PONG` answers"
/// left exposed.
///
/// The order is made, not waited for. The link is frozen first (the proxy
/// `SIGSTOP`ped), so the `PING` the change sends cannot be answered yet;
/// `-v`'s `network changed` line says the question is out; only then does
/// the terminal stop reading and the link thaw, so the answer comes back
/// behind a backlog of output into a client that is about to block. The
/// 7 s pause is the stimulus: more than twice `ACS_NETCHECK_MS`, which is
/// 3 s here rather than the 2 s default so the frozen spell before the
/// stall — time the host *is* answerable for — has room on a loaded
/// machine. `RESUMED` is printed only once the flag file exists, written
/// after the terminal drains again, so seeing it is the client reading the
/// host after the stall and having kept the link.
#[test]
fn a_terminal_stall_during_a_netcheck_is_not_a_dead_link() {
    let remote = Remote::installed();
    // The master keeps a client that is not reading (acs-ode); this is
    // about the client's judgement of the host.
    remote.remote_env(&[
        ("ACS_DEAD_MS", ms(OUTLAST_ONE_WAIT).as_str()),
        ("ACS_PING_MS", ms(OUTLAST_ONE_WAIT / 3).as_str()),
    ]);
    let go = remote.root.path().join("go");
    let ticks = remote.root.path().join("ticks");
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), "100".to_string()),
        ("ACS_PING_MS".to_string(), ms(OUTLAST_ONE_WAIT / 3)),
        ("ACS_DEAD_MS".to_string(), ms(OUTLAST_ONE_WAIT)),
        ("ACS_NETCHECK_MS".to_string(), "3000".to_string()),
    ];
    env.extend(watch.env());
    let cmd = format!(
        "echo up; while true; do head -c 20000 /dev/zero | tr '\\0' y; \
         [ -f '{go}' ] && printf RESUMED; echo; printf . >> '{ticks}'; sleep 0.02; done",
        go = go.display(),
        ticks = ticks.display(),
    );
    let mut c = Client::start_env(
        &remote,
        &["-v", "devbox", "spd", "--", &sh_c(&cmd)],
        &refs(&env),
    );
    c.wait_for("up", T);
    let dialled = remote.connections();
    let pid = *remote.transport_pids().last().unwrap();
    // The link holds still, so the question cannot be answered yet.
    acs::sys::kill(pid, libc::SIGSTOP).unwrap();
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    // The question is out. The program goes on printing into the frozen
    // link until the master's queue for this client is full and the
    // buffers between are too — 200 KB against the 64 KiB a read takes —
    // so the answer, queued after all of it, cannot be read in the same
    // pass as the output the client is about to block on.
    let base = frames(&ticks);
    wait_frames(&ticks, base, 10);
    // Now the terminal stalls, and the answer comes back behind output the
    // client cannot write.
    c.set_paused(true);
    acs::sys::kill(pid, libc::SIGCONT).unwrap();
    std::thread::sleep(Duration::from_secs(7));
    c.set_paused(false);
    std::fs::write(&go, "").unwrap();
    c.wait_for("RESUMED", T);
    assert_eq!(
        remote.connections(),
        dialled,
        "a terminal stall cost a redial: {}",
        c.text()
    );
    assert!(!c.text().contains("reconnecting"), "{}", c.text());
}

/// acs-ft1, the other half: a network change under a link that is *still
/// working* costs nothing — no redial, and so not a byte of what was typed
/// (keys typed into a redial are discarded, DESIGN §5.2). Dropping a live
/// session because an address moved would be the worse bug of the two.
///
/// Nothing is timed (acs-o8h). The program's own output is the clock: the
/// ticker sleeps 10 ms between lines, so a hundred more of them cannot
/// have taken less than a second — twice the 500 ms the change gives the
/// host here — and the connection count after them is the assertion.
#[test]
fn a_network_change_on_a_live_link_costs_nothing() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env: Vec<(String, String)> = FAST
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    env.push(("ACS_NETCHECK_MS".to_string(), "500".to_string()));
    env.extend(watch.env());
    let mut c = start(&remote, "keep", TICKER, &refs(&env));
    c.wait_for("#20#", T);
    let dialled = remote.connections();
    // A VPN came up: the addresses moved, and the link over the one that
    // did not is untouched.
    watch.set_networks("192.168.1.5/24\n10.8.0.2/24\n");
    watch.hint();
    let target = last_number(&c) + 100;
    c.wait_for(&format!("#{target}#"), T);
    assert_eq!(
        remote.connections(),
        dialled,
        "a live link was redialled for a network change: {}",
        c.text()
    );
    assert_consecutive(&c.text());
}

/// acs-4i2: under `-v` the watcher says what it made of a hint, so a
/// watcher that has quietly stopped emitting is no longer indistinguishable
/// from a network that did not move.
///
/// That is the whole failure mode the bead is about. The hint is not merely
/// a shortcut any more: since acs-6p8 it decides whether an offline wait is
/// cut short, and since acs-ft1 whether a connected session is probed and
/// replaced in 1–2 s instead of 10. If the platform stopped delivering — a
/// macOS release changing which messages accompany a roam, a VPN coming up
/// without moving an address `LocalNet::usable` accepts — there is no error
/// and no log: the absence of a hint looks exactly like a quiet network.
///
/// The line is a reader of the decision and not part of it, which is what
/// the rest of this test says: the hint that produced it changed no
/// network, so the wait it landed in still runs to its deadline. Four
/// times `T` of backoff against `T`, as acs-7wu left it, and nothing is timed
/// — the detach at the end is the proof, since a wait cut short puts the
/// client in a redial where what is typed is flushed rather than read.
#[test]
fn under_v_a_hint_that_changed_nothing_says_so_and_still_ends_nothing() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS))];
    env.extend(watch.env());
    let mut c = Client::start_env(
        &remote,
        &["-v", "devbox", "vq", "--", &sh_c("echo up; sleep 60")],
        &refs(&env),
    );
    // The session announcement first: this is the one client in this file
    // that runs under `-v`, so the whole prelude is echoed above and the
    // two letters of `up` must be looked for after it (acs-ryz).
    c.wait_session("vq");
    c.wait_for("up", T);
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();
    // The kernel says something while this machine is on the networks it
    // was on. Without `-v` that is silence; with it, a line.
    watch.hint();
    c.wait_for(
        "acs: network hint: still on 192.168.1.5/24 — not a change",
        T,
    );
    // And still not a change: the wait was never cut short.
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/vq", T);
    assert_eq!(
        remote.connections(),
        dialled,
        "the wait was cut short by a hint that changed nothing: {}",
        c.text()
    );
}

/// The other half of acs-4i2's line: a hint that *did* move an address
/// names both sets, and is still the change it was — the redial follows.
///
/// Read together with the test above, the pair is what makes the trace
/// usable as evidence: one line for every hint, saying which of the two it
/// was, and neither of them changing what the hint is worth.
#[test]
fn under_v_a_real_change_names_the_networks_and_still_redials() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS))];
    env.extend(watch.env());
    let mut c = Client::start_env(
        &remote,
        &["-v", "devbox", "vc", "--", &sh_c(TICKER)],
        &refs(&env),
    );
    c.wait_for("#10#", T);
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    // Inside `T`, against four times `T` of backoff: only the change can have
    // brought this on.
    remote.wait_more_connections(dialled, 1, T);
}

/// Regression (acs-0n8): a change the early-redial rate limit suppressed is
/// **not spent**. The kernel's next word about the same move is the same
/// change again, instead of being answered "not a change" against a set of
/// networks that has already moved.
///
/// The drop path is driven rather than waited for. `ACS_EARLY_MS` is four
/// times `T` here, so the rate limit is open for exactly one early redial and
/// shut for everything after it — no wall clock decides which side of it a
/// change lands on. The first change takes that redial (refused, so the
/// client is back in the wait with the limit now closed); the second is
/// read and suppressed; and the third hint moves nothing at all, so what
/// the client says about it is the whole assertion:
///
/// - as it was, the second change was committed as it was read, so this
///   hint compared 172.16.0.5/24 against 172.16.0.5/24 and said *not a
///   change* — the change was not deferred, it was gone, and only the
///   backoff (four times `T` here, 30 s at worst in life) recovered it;
/// - now the networks held still say 10.0.0.5/24, so the same change is
///   named again.
///
/// `-v` for those lines, which is why the session announcement is waited
/// for first (acs-ryz). And the change offered again does *not* redial: the
/// rate limit is still what it was, which the connection count and the
/// detach at the end say together.
#[test]
fn a_change_the_rate_limit_suppressed_is_offered_again() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
        ("ACS_EARLY_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
    ];
    env.extend(watch.env());
    let mut c = Client::start_env(
        &remote,
        &["-v", "devbox", "ea", "--", &sh_c(TICKER)],
        &refs(&env),
    );
    c.wait_session("ea");
    c.wait_for("#10#", T);
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();

    // The first change takes the one early redial the limit allows. It is
    // refused, so nothing connects and the client is back in the wait —
    // which is what the second status line says.
    remote.refuse_one_dial();
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);

    // A second genuine change, inside the four times `T`: read, and dropped.
    watch.set_networks("172.16.0.5/24\n");
    watch.hint();
    c.wait_for("acs: network changed: 10.0.0.5/24 → 172.16.0.5/24", T);
    c.wait_for("acs: network change not acted on", T);

    // The kernel says something more while the machine is on exactly the
    // networks that change left it on. The same change, named again.
    watch.hint();
    c.wait_for("acs: network changed: 10.0.0.5/24 → 172.16.0.5/24", T);

    // Offered again is not acted on again: the rate limit is untouched, so
    // nothing dialled. The refusal above is spent, so a second early redial
    // would have connected — and a wait cut short puts the client in a
    // redial, where what is typed is flushed rather than read, so the
    // detach would not arrive either (acs-6p8).
    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/ea", T);
    assert_eq!(
        remote.connections(),
        dialled,
        "the change offered again redialled inside the rate limit: {}",
        c.text()
    );
}

/// The client's arguments for a session `name` running a program that
/// reads lines and says what it got, under `-v`, which the network tests
/// read the watcher's decisions off.
fn echoing(name: &str) -> Vec<&str> {
    vec![
        "-v",
        "devbox",
        name,
        "--",
        "/bin/sh -c 'echo up; while read l; do echo got:$l; done'",
    ]
}

/// The environment of a handshake test: `watch`'s stand-ins, no offline
/// wait to read a hint in its place (the free first redial goes at once,
/// acs-iyq, and the one after it waits four times `T`), and dial and redial
/// timeouts of four times `T` too, so a client that waited one
/// out cannot pass anything here.
fn handshake_env(watch: &NetWatch) -> Vec<(String, String)> {
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
        ("ACS_DIAL_TIMEOUT_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
        ("ACS_REDIAL_TIMEOUT_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
    ];
    env.extend(watch.env());
    env
}

/// Regression (acs-0n8), the other drop path: a change that arrives between
/// the dial and the `WELCOME` is not spent either — when it is one the
/// handshake lets pass (acs-xo1): a network that appeared beside the one
/// the dial was made from leaves the dial's own address where it was.
///
/// The host accepts the connection, prints its marker and then says nothing
/// (as `a_silent_host_is_given_up_on` uses it), so the client sits in the
/// handshake with a generous dial timeout — long enough that nothing here
/// is racing it. The connection count says the dial was neither abandoned
/// nor replaced.
///
/// Same shape as the test above: two hints for one move, and the second one
/// has to name the change again rather than answer "not a change".
#[test]
fn a_network_that_only_appeared_leaves_the_handshake_alone() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let mut c = Client::start_env(&remote, &echoing("hs"), &refs(&env));
    c.wait_session("hs");
    c.wait_for("up", T);
    // Every connection from here on goes quiet once accepted.
    remote.silence(Some(&acs::proto::ready_line()));
    remote.cut_link();
    // The redial's own marker, which `-v` prints: the link is made and the
    // client is in it waiting for a WELCOME that never comes. Hinting
    // before this point would be read by the link that is *still up* — the
    // client examines the watcher in the same pass it notices the cut —
    // and acted on as acs-ft1's ping instead.
    c.wait_for("timing: redial: ACS-READY seen", T);
    let handshaking = remote.connections();

    // A second network appears while that dial is still owed a WELCOME.
    watch.set_networks("192.168.1.5/24\n10.0.0.5/24\n");
    watch.hint();
    let named = "acs: network changed: 192.168.1.5/24 → 10.0.0.5/24 192.168.1.5/24";
    c.wait_for(named, T);
    c.wait_for("acs: network change not acted on", T);

    // The kernel's next word about the same move.
    watch.hint();
    c.wait_for(named, T);
    c.wait_for("acs: network change not acted on", T);
    assert_eq!(
        remote.connections(),
        handshaking,
        "a network appearing abandoned the handshake: {}",
        c.text()
    );
    // The client is left in its handshake; dropping it kills it.
}

/// acs-xo1: a network change that takes away the network a link past its
/// marker was made on abandons the handshake and dials again at once,
/// instead of waiting out the dial timeout for a `WELCOME` that went with
/// the address.
///
/// The connection goes quiet after its marker, and the dial timeout is
/// four times `T`: only abandoning it brings the session back inside `T`.
#[test]
fn a_network_that_went_during_the_handshake_is_dialled_again_at_once() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let mut c = Client::start_env(&remote, &echoing("hg"), &refs(&env));
    c.wait_session("hg");
    c.wait_for("up", T);
    remote.silence(Some(&acs::proto::ready_line()));
    remote.cut_link();
    c.wait_for("timing: redial: ACS-READY seen", T);
    let handshaking = remote.connections();
    // The next connection is a good one: what the client does with the
    // change is all that decides whether it is ever made.
    remote.silence(None);
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("the network moved under the handshake — dialing again", T);
    c.wait_resumed();
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    assert_eq!(remote.connections(), handshaking + 1, "{}", c.text());
}

/// acs-xo1, before the marker: a redial still in ssh's handshake when the
/// network it was made from goes is killed and made again at once. The
/// dial is held short of the remote command for good, so without the
/// change it would sit there for the whole four times `T`.
#[test]
fn a_network_that_went_during_a_redial_is_dialled_again_at_once() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let mut c = Client::start_env(&remote, &echoing("dg"), &refs(&env));
    c.wait_session("dg");
    c.wait_for("up", T);
    remote.hold_dial();
    let dialled = remote.connections();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    c.wait_until("the client has left raw mode to redial", |c| c.echo_on(), T);
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("the network moved under the dial — dialing again", T);
    // The second dial is made while the first is still held.
    remote.wait_more_connections(dialled, 2, T);
    remote.release_dial();
    c.wait_resumed();
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    assert_eq!(remote.connections(), dialled + 2, "{}", c.text());
}

/// acs-xo1: the first connection too — a named session's, and plain
/// `acs <host>`'s, whose first dial is the session menu's (DESIGN §4.4).
/// That is the four-times-`T` case.
#[test]
fn a_network_that_went_during_the_first_dial_is_dialled_again_at_once() {
    for args in [&["-v", "devbox", "fd"][..], &["-v", "devbox"][..]] {
        let remote = Remote::installed();
        let watch = NetWatch::new("192.168.1.5/24\n");
        let env = handshake_env(&watch);
        remote.hold_dial();
        let base = remote.connections();
        let mut c = Client::start_env(&remote, args, &refs(&env));
        remote.wait_more_connections(base, 1, T);
        watch.set_networks("10.0.0.5/24\n");
        watch.hint();
        c.wait_for("the network moved under the dial — dialing again", T);
        remote.wait_more_connections(base, 2, T);
        remote.release_dial();
        c.wait_for("new session '", T);
        assert_eq!(remote.connections(), base + 2, "{args:?}: {}", c.text());
    }
}

/// acs-xo1 and acs-8ax: a redial whose ssh is asking for a password is not
/// abandoned for a network change, because that would throw away what the
/// user is typing at it. The change is dropped, not spent (acs-0n8), and
/// the answer still reaches ssh.
#[test]
fn a_network_change_leaves_a_redial_asking_for_a_password_alone() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let mut c = Client::start_env(&remote, &echoing("pa"), &refs(&env));
    c.wait_session("pa");
    c.wait_for("up", T);
    let answer = remote.prompt_on_next_dial();
    let dialled = remote.connections();
    remote.cut_link();
    c.wait_for("Password: ", T);
    // The line saying so waits for the prompt to be over (acs-esyy), so
    // the client having judged the change is what is waited for here.
    watch.move_to_and_wait("10.0.0.5/24\n");
    c.send(b"hunter2\r");
    c.wait_for("acs: network change not acted on", T);
    c.wait_resumed();
    c.send(b"after\r");
    c.wait_for("got:\x0cafter", T);
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    assert_eq!(remote.connections(), dialled + 1, "{}", c.text());
}

/// Regression (acs-esyy): acs's own lines are not written into ssh's
/// prompt. With `-v`, the network watcher's trace printed while a redial
/// had handed ssh the terminal, so the prompt read `Password: acs:
/// network …`; it is now held until acs has the terminal back, and
/// written then.
///
/// Two hints, each waited for: the second can only be read once the first
/// has been judged and every line about it raised, so whatever the first
/// would have printed into the prompt is on the screen by then.
#[test]
fn a_redial_prompt_is_not_interrupted_by_v_lines() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let mut c = Client::start_env(&remote, &echoing("vp"), &refs(&env));
    c.wait_session("vp");
    c.wait_for("up", T);
    let answer = remote.prompt_on_next_dial();
    remote.cut_link();
    c.wait_for("Password: ", T);
    watch.move_to_and_wait("10.0.0.5/24\n");
    watch.move_to_and_wait("10.0.0.5/24\n");
    let text = c.text();
    let prompt = text.rfind("Password: ").unwrap();
    let at_prompt = &text[prompt..];
    assert!(
        !at_prompt.contains("acs:"),
        "a line written into the prompt: {at_prompt:?}"
    );
    c.send(b"hunter2\r");
    // Held, not dropped: written once acs has the terminal back, ahead of
    // the resume.
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    c.wait_resumed();
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
}

/// acs-xo1: the same on the first connection, whose dial shares acs's
/// cooked terminal with ssh — there the prompt is seen by the echo it
/// turns off.
#[test]
fn a_network_change_leaves_a_first_dial_asking_for_a_password_alone() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let answer = remote.prompt_on_next_dial();
    let base = remote.connections();
    let mut c = Client::start_env(&remote, &echoing("pf"), &refs(&env));
    c.wait_for("Password: ", T);
    // Waited for: read, judged and left alone while the prompt is up. The
    // line saying so waits for the password (acs-vwny).
    watch.move_to_and_wait("10.0.0.5/24\n");
    c.send(b"hunter2\r");
    c.wait_for("acs: network change not acted on", T);
    c.wait_session("pf");
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
    assert_eq!(remote.connections(), base + 1, "{}", c.text());
}

/// Regression (acs-vwny): acs-esyy's hold on the first connection, whose
/// ssh shares acs's cooked terminal and so never hands it over. The prompt
/// is seen by the echo it turns off: a `-v` line raised while it is up —
/// here the network watcher's trace — waits for the password rather than
/// reading `Password: acs: network changed: …`, and is written once the
/// echo is back.
///
/// Two hints, each waited for, as in the redial's test above.
#[test]
fn a_first_dial_prompt_is_not_interrupted_by_v_lines() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let env = handshake_env(&watch);
    let answer = remote.prompt_on_next_dial();
    let mut c = Client::start_env(&remote, &echoing("fp"), &refs(&env));
    c.wait_for("Password: ", T);
    watch.move_to_and_wait("10.0.0.5/24\n");
    watch.move_to_and_wait("10.0.0.5/24\n");
    let text = c.text();
    let prompt = text.rfind("Password: ").unwrap();
    let at_prompt = &text[prompt..];
    assert!(
        !at_prompt.contains("acs:"),
        "a line written into the prompt: {at_prompt:?}"
    );
    c.send(b"hunter2\r");
    // Held, not dropped.
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    c.wait_session("fp");
    let said = std::fs::read_to_string(&answer).unwrap_or_default();
    assert_eq!(said.trim(), "hunter2");
}

/// A flapping interface is still **one** redial (acs-6p8's storm, kept out
/// by acs-0n8).
///
/// Deferring a change rather than dropping it would be a storm again if the
/// deferred ones queued. They cannot: what a hint offers is the networks of
/// the moment compared against the set of the last redial, made afresh
/// every time, so four changes with nobody acting on them are still one
/// change when somebody does. `src/netwatch.rs`'s own test says that
/// against the watcher; this one says it of the client, which is where the
/// redial actually happens.
///
/// `ACS_EARLY_MS` is four times `T` so the whole flap lands inside one
/// interval, with no wall clock deciding it. The first change spends the
/// one early redial and is refused — so the refusal is spent too, and any
/// second redial would connect and show in the count.
#[test]
fn a_flapping_interface_is_one_redial() {
    let remote = Remote::installed();
    let watch = NetWatch::new("192.168.1.5/24\n");
    let mut env = vec![
        ("ACS_BACKOFF_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
        ("ACS_EARLY_MS".to_string(), ms(OUTLAST_TWO_WAITS)),
    ];
    env.extend(watch.env());
    let mut c = Client::start_env(
        &remote,
        &["-v", "devbox", "fl", "--", &sh_c(TICKER)],
        &refs(&env),
    );
    c.wait_session("fl");
    c.wait_for("#10#", T);
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);
    let dialled = remote.connections();

    // The interface comes and goes: every step of it moves an address, so
    // every one of them is a change and not a mention.
    remote.refuse_one_dial();
    watch.set_networks("10.0.0.5/24\n");
    watch.hint();
    c.wait_for("acs: network changed: 192.168.1.5/24 → 10.0.0.5/24", T);
    // The one redial the limit allows, refused: back in the wait.
    c.wait_for(&format!("reconnecting in {}", secs(OUTLAST_TWO_WAITS)), T);

    // Three more changes with nobody able to act on any of them. Each is
    // named against 10.0.0.5/24 — the set the *redial* left held — which
    // is the whole of why nothing queues: there is one comparison, not a
    // list of changes waiting their turn.
    for to in ["10.0.0.6/24", "10.0.0.7/24", "10.0.0.8/24"] {
        watch.set_networks(&format!("{to}\n"));
        watch.hint();
        // Waited for one at a time, so each hint is a drain of its own and
        // the three are three changes rather than one.
        c.wait_for(&format!("acs: network changed: 10.0.0.5/24 → {to}"), T);
        c.wait_for("acs: network change not acted on", T);
    }

    c.send(&command(b'd'));
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/fl", T);
    assert_eq!(
        remote.connections(),
        dialled,
        "a flap of four changes dialled more than once: {}",
        c.text()
    );
}

// ---- bug hunt 2026-09-18 -----------------------------------------------------

/// Regression (acs-znr): a host that accepts the connection and then says
/// nothing — before its marker, or after it, instead of WELCOME — is given
/// up on in time rather than waited for forever.
///
/// The clock is the host's, so the test does not read it (acs-o8h). A
/// silenced connection holds the link open for twice `T`, well past the `T`
/// the helpers wait to, so "waited for forever" is a client that never
/// exits — and both give-up messages are formatted from the very `Duration`
/// that was used as the deadline, so the line naming 0.5 s *is* the
/// assertion that the configured limit was the one applied. An `elapsed() <
/// 5 s` around all of it added nothing to either and asked the host to have
/// started a process, dialled and exited inside five seconds.
#[test]
fn a_silent_host_is_given_up_on() {
    let ready = acs::proto::ready_line();
    for said in ["", ready.as_str()] {
        let remote = Remote::installed();
        remote.silence(Some(said));
        let mut c = start(
            &remote,
            "sl",
            "echo up; sleep 30",
            &[("ACS_DIAL_TIMEOUT_MS", "500")],
        );
        c.wait_for("no answer from devbox within 0.5 s", T);
        assert_eq!(c.wait(T), 255, "{said:?}: {}", c.text());
    }
}

/// Regression (acs-znr): a redial into a host that has gone quiet times out
/// and returns to the backoff wait — and reconnects once the host answers.
///
/// The redial timeout **is** the subject here, so it stays a stretch of
/// wall clock: one second of it. It used to be `ACS_DIAL_TIMEOUT_MS`, which
/// set the first connection's deadline too, and four seconds was not
/// enough for that one under parallel copies of the suite with `dd` beside
/// them — `no answer from devbox within 4 s` before the session had even
/// started — so acs-ryz widened it to ten and the test took twenty. The
/// redial has a knob of its own now (acs-p46), and the first connection
/// keeps its four times `T`, set here explicitly: a client that applied that
/// to the redial would make no second attempt inside `T`. So this is also
/// the test that the two deadlines are separate.
#[test]
fn a_redial_into_a_silent_host_returns_to_the_backoff() {
    let remote = Remote::installed();
    let dial = ms(OUTLAST_TWO_WAITS);
    let mut env = FAST.to_vec();
    env.push(("ACS_DIAL_TIMEOUT_MS", &dial));
    env.push(("ACS_REDIAL_TIMEOUT_MS", "1000"));
    let mut c = start(&remote, "rs", "echo up; cat", &env);
    c.wait_for("up", T);
    let dialled = remote.connections();
    remote.silence(Some(""));
    remote.cut_link();
    // Redials time out one after another instead of one hanging.
    remote.wait_more_connections(dialled, 2, T);
    remote.silence(None);
    // Resumed: the status line's title is popped, and keys go through.
    c.wait_for("\x1b[23;0t", T);
    c.send(b"hello\r");
    c.wait_for("hello", T);
}

/// acs-p46: a short redial deadline does not shorten the first
/// connection's. The first dial is held — as one waiting on a passphrase
/// or a key touch is — for three times the redial timeout, and then let
/// through: the session starts, and nothing gave up on it. Held rather
/// than slowed, so a stalled host only makes the test slower (acs-o8h);
/// the sleep is the stimulus, and a starved host can only lengthen it.
#[test]
fn a_short_redial_deadline_leaves_the_first_connection_its_own() {
    let remote = Remote::installed();
    let mut env = FAST.to_vec();
    env.push(("ACS_REDIAL_TIMEOUT_MS", "300"));
    let dialled = remote.connections();
    remote.hold_dial();
    let mut c = start(&remote, "fd", "echo up; cat", &env);
    remote.wait_more_connections(dialled, 1, T);
    std::thread::sleep(Duration::from_millis(900));
    remote.release_dial();
    c.wait_for("up", T);
    assert!(!c.text().contains("no answer"), "{}", c.text());
}

/// Regression (acs-omt2): a redial that runs out its whole timeout against
/// a silent host does not reset the backoff, however long it took. The
/// reset is for a connection that *served* the threshold, WELCOME to loss;
/// a redial's timeout is the threshold's 30 s too, so counting the dial
/// handed out a free immediate attempt after every silent dial and the
/// backoff never climbed.
///
/// Here the redial timeout equals the reset threshold, as the defaults do,
/// and the waits still go 0 → 1 s → 2 s. Two seconds of each: the first
/// connection is no longer held to the redial's deadline (acs-p46), so
/// the ten that used to protect it are not needed.
#[test]
fn a_silent_redial_as_long_as_the_reset_threshold_keeps_the_backoff_climbing() {
    let remote = Remote::installed();
    let mut env = FAST.to_vec();
    env.retain(|(k, _)| *k != "ACS_BACKOFF_MS");
    env.push(("ACS_BACKOFF_MS", "1000"));
    env.push(("ACS_REDIAL_TIMEOUT_MS", "2000"));
    env.push(("ACS_BACKOFF_RESET_MS", "2000"));
    let mut c = start(&remote, "rb", "echo up; cat", &env);
    c.wait_for("up", T);
    remote.silence(Some(""));
    remote.cut_link();
    c.wait_for("reconnecting now", T);
    // Each silent dial takes the full threshold and the wait still grows.
    c.wait_for("reconnecting in 1s", T);
    c.wait_for("reconnecting in 2s", T);
    remote.silence(None);
    c.wait_for("\x1b[23;0t", T);
    c.send(b"hello\r");
    c.wait_for("hello", T);
}

/// Regression (acs-qrn): when the session ends while the link is down, the
/// status line and the title pushed for it are taken back.
#[test]
fn a_session_ending_during_an_outage_leaves_no_status_behind() {
    let remote = Remote::installed();
    let flag = remote.root.path().join("end");
    let cmd = format!(
        "echo up; while [ ! -f '{}' ]; do sleep 0.05; done; exit 3",
        flag.display()
    );
    let mut c = start(
        &remote,
        "se",
        &cmd,
        &[
            ("ACS_BACKOFF_MS", "1500"),
            ("ACS_PING_MS", "200"),
            ("ACS_DEAD_MS", "800"),
        ],
    );
    c.wait_for("up", T);
    // Refused the free attempt (acs-iyq), the client is in its 1.5 s wait:
    // the program has ended long before it dials again.
    remote.refuse_one_dial();
    remote.cut_link();
    c.wait_for("reconnecting in", T);
    // The program ends while nobody is attached.
    std::fs::write(&flag, "").unwrap();
    assert_eq!(c.wait(T), 4, "{}", c.text());
    c.wait_for("the session has ended", T);
    let text = c.text();
    let pushed = text.rfind("\x1b[22;0t").expect("a title was pushed");
    assert!(
        text[pushed..].contains("\x1b[23;0t"),
        "the title was not popped: {:?}",
        &text[pushed..]
    );
    assert!(c.echo_on());
}

/// Arming command mode rings the bell whether the link is up or not.
///
/// The backoff is four times `T`, as everywhere else in this file that wants
/// both halves of a double tap inside one offline wait: it was twenty
/// seconds, which is plenty until it is not, and nothing wants it back
/// (acs-7wu, acs-ryz).
///
/// Nothing here is timed. The two writes cannot be merged into one, because
/// a feed that ends with the action key never leaves the detector armed and
/// so never rings the bell this test is named for — so `d` has to arrive
/// after the BEL, under the window to choose a command key. That used to be
/// a bare two-second constant with no knob, the last wall-clock window in
/// this file (acs-ryz); since acs-mq0 `ACS_ESCAPE_TIMEOUT_MS` sets that
/// window too, so `T` here buys the second write the same room
/// every other wait in the suite has.
#[test]
fn the_bell_rings_while_the_link_is_down_too() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "ob",
        "echo up; sleep 30",
        &[
            ("ACS_BACKOFF_MS", ms(OUTLAST_TWO_WAITS).as_str()),
            ("ACS_ESCAPE_TIMEOUT_MS", ms(T).as_str()),
        ],
    );
    c.wait_for("up", T);
    remote.refuse_one_dial();
    remote.cut_link();
    // The end of the wait's status line (its title has a BEL of its own).
    // `in …` and not the free attempt's line (acs-iyq): the double tap
    // below is only read while the client is waiting, not while it dials.
    c.wait_for(
        &format!(
            "in {} (Ctrl-] Ctrl-] d to detach)\x1b[0m\x1b8",
            secs(OUTLAST_TWO_WAITS)
        ),
        T,
    );
    // One write, so the double tap cannot be split across the escape
    // window by a host that deschedules the client between the two presses
    // (acs-o8h): 50 ms of sleep inside the default 400 ms was the tightest
    // wall-clock gap in this file. The window is `T` here now,
    // so one write is belt and braces rather than the thing holding it up.
    c.send(&[0x1d, 0x1d]);
    c.wait_for("\x07", T);
    c.send(b"d");
    assert_eq!(c.wait(T), 0);
}

/// Regression (acs-wxa): the command-key window set with
/// `ACS_ESCAPE_TIMEOUT_MS` also applies while the link is down.
///
/// The gap between the presses is the subject here, so it stays — but as a
/// floor rather than as a window (acs-o8h). The second press has to land
/// *more* than the default 400 ms after the first, and `sleep` never
/// returns early, so a starved host can only make the gap longer than the
/// test needs. What the gap bought is then read off the client instead of
/// off the clock: arming command mode rings the bell (DESIGN §6.1), so the
/// BEL is the client saying it still had the first press a second later.
/// The configured window is a whole `T` wide so that the end of the gap the
/// test has no hold over — the two scheduling hops around the second press
/// — has the room every other wait in the suite has. Since acs-mq0 that
/// same setting is also the window to choose the command key, so the `d`
/// after the BEL is no longer racing a two-second constant either: the last
/// wall-clock window acs-ryz had to document here is gone. The backoff outlasts
/// the gap so that both presses land in the same offline wait, which is
/// what this test is about; it no longer has to outlast the *window*, now
/// that a redial attempt under a held press keeps it (acs-e80, below).
#[test]
fn the_escape_window_is_the_same_offline() {
    let remote = Remote::installed();
    let mut c = start(
        &remote,
        "ew",
        "echo up; sleep 30",
        &[
            ("ACS_BACKOFF_MS", ms(OUTLAST_TWO_WAITS).as_str()),
            ("ACS_ESCAPE_TIMEOUT_MS", ms(T).as_str()),
        ],
    );
    c.wait_for("up", T);
    remote.refuse_one_dial();
    remote.cut_link();
    // Past the end of the wait's status line, whose title carries a BEL of
    // its own — `in …` of the backoff, so both presses land in the offline wait rather
    // than the first one in the free redial (acs-iyq).
    c.wait_for(
        &format!(
            "in {} (Ctrl-] Ctrl-] d to detach)\x1b[0m\x1b8",
            secs(OUTLAST_TWO_WAITS)
        ),
        T,
    );
    c.send(&[0x1d]);
    // Well past the default 400 ms window, inside the configured one.
    std::thread::sleep(Duration::from_millis(1000));
    c.send(&[0x1d]);
    // The double tap was still a double tap: command mode armed.
    c.wait_for("\x07", T);
    c.send(b"d");
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/ew", T);
}

/// Regression (acs-e80): the detector lives as long as the client, not as
/// long as a link (DESIGN §6.1), so a command key held when the link dies
/// is still the first press of the double tap after redial attempts have
/// come and gone. `offline()` used to build a fresh one on every entry, and
/// `serve()` one per link, so the press was dropped without a trace.
///
/// The backoff here is `FAST`'s 100 ms against twice `T` of escape window —
/// the inverse of the constant `the_escape_window_is_the_same_offline`
/// needed before the fix, and the combination the bug is reachable with:
/// someone who widened `ACS_ESCAPE_TIMEOUT_MS` because 400 ms is too quick
/// for them.
///
/// Nothing here is timed (acs-ryz). The first press goes in while the
/// client is online and certainly reading stdin, so it cannot miss a
/// window; the redial attempt is *held* short of the remote command and
/// then cut, which is the host failing it at a moment the test picks; a
/// further connection is the client saying the offline wait came back
/// under the held press; and the second press goes in only once the
/// session is back, where there is no deadline to race. The one floor is
/// that the whole round trip fits inside the escape window, and twice `T`
/// is many times what the nominal few seconds need.
///
/// It used to fail that attempt with a four-second `ACS_DIAL_TIMEOUT_MS`
/// against a silenced host — a deadline the **first** connection had to
/// beat as well, which is the thing that actually went red: two of
/// twenty-four runs under parallel copies plus `dd` died on
/// `no answer from devbox within 4 s` before the session existed. A held
/// dial ends when the test says so, so a stall only makes the test slower
/// (acs-o8h).
#[test]
fn a_held_command_key_survives_a_redial_attempt() {
    let remote = Remote::installed();
    let window = ms(OUTLAST_ONE_WAIT);
    let mut env = FAST.to_vec();
    env.push(("ACS_ESCAPE_TIMEOUT_MS", &window));
    let mut c = start(&remote, "hk", "echo up; cat", &env);
    c.wait_for("up", T);
    // Half of Ctrl-] Ctrl-] d, and then the link goes.
    c.send(&[0x1d]);
    let dialled = remote.connections();
    remote.hold_dial();
    remote.cut_link();
    // The redial attempt, held short of the remote command — and then cut,
    // so it fails as a dial into a host that stopped answering does.
    remote.wait_more_connections(dialled, 1, T);
    remote.cut_link();
    remote.release_dial();
    // The offline wait came back and dialled again, all under the press.
    remote.wait_more_connections(dialled, 2, T);
    c.wait_resumed();
    // Still the first press: this completes the double tap and detaches.
    c.send(&[0x1d, b'd']);
    assert_eq!(c.wait(T), 0, "{}", c.text());
    c.wait_for("detached from devbox/hk", T);
}

/// Regression (acs-wnhd): a lone command key whose window runs out during
/// a redial, before the WELCOME, is dropped like any key typed into a dial
/// (DESIGN §5.2, §6.1). `serve()` released it as INPUT whether or not the
/// link had been welcomed, so the same press reached the program or not
/// depending on whether the window ended a few milliseconds before or
/// after the host answered.
///
/// The press goes in online; the redial is held short of the remote
/// command for longer than the window, so the window has certainly run
/// out before the dial can be answered — the sleep is a floor, and a slow
/// host only makes it longer. After the resume a marker line goes to `cat`,
/// and the press must not be in front of it: neither the pty's `^]` echo
/// nor the byte itself.
#[test]
fn a_command_key_expiring_in_a_redial_is_dropped() {
    let remote = Remote::installed();
    let mut env = FAST.to_vec();
    env.push(("ACS_ESCAPE_TIMEOUT_MS", "1000"));
    let mut c = start(&remote, "xd", "echo up; cat", &env);
    c.wait_for("up", T);
    c.send(&[0x1d]);
    let dialled = remote.connections();
    remote.hold_dial();
    remote.cut_link();
    remote.wait_more_connections(dialled, 1, T);
    std::thread::sleep(Duration::from_millis(2500));
    remote.release_dial();
    c.wait_resumed();
    c.send(b"mark\r");
    c.wait_for("mark", T);
    let text = c.text();
    let after = &text[text.find("up").unwrap_or(0)..];
    assert!(
        !after.contains("^]") && !after.contains('\x1d'),
        "the expired command key reached the program:\n{after:?}"
    );
}

// ---- the status line over an unfinished sequence (acs-p4u) -----------------

/// A program that stops in the middle of an escape sequence and stays
/// there until this test lets it past a fifo: `open` is written, then
/// nothing, then `rest`. The link is cut while it is stopped, which is
/// where the status line goes up — in the middle of `open`.
///
/// Nothing here is timed. The window is held open by the program, not by a
/// sleep, and every wait is on something the client has printed.
fn stopped_mid_sequence(gate: &Path, open: &str, rest: &str) -> String {
    make_fifo(gate);
    format!(
        "printf 'ready\\n'; printf '{open}'; cat '{}' >/dev/null; printf '{rest}'; sleep 60",
        gate.display()
    )
}

/// Ctrl-L after a resume is the program's own stream — echoed back by the
/// remote pty — and it may land anywhere in it. These tests are about the
/// bytes **acs** writes, so they leave it out.
fn no_redraw() -> Vec<(&'static str, &'static str)> {
    let mut env = FAST.to_vec();
    env.push(("ACS_REDRAW_ON_RECONNECT", "0"));
    env
}

/// acs-p4u: the status line goes up **because** the link died, which may
/// have been in the middle of a sequence the last frame opened — the
/// decoder delivers whole frames, so the one that was cut is discarded and
/// the last one delivered may well end mid-CSI. Written straight out, the
/// explanation the frozen terminal is owed is what destroys that sequence:
/// its leading ESC cancels the CSI, and the byte that would have finished
/// it arrives on the resume and is printed as a letter.
///
/// So the line is written over the stream and not into it: the sequence is
/// ended first (ST) and re-opened after, byte for byte, and the program's
/// final byte still means what the program meant by it.
#[test]
fn the_status_line_gives_back_the_csi_it_interrupted() {
    let remote = Remote::installed();
    let gate = remote.root.path().join("csi-gate");
    // A colour, split: everything but the final `m`.
    let prog = stopped_mid_sequence(&gate, "\\033[1;31", "mRED");
    let mut c = start(&remote, "csi", &prog, &no_redraw());
    c.wait_for("ready", T);
    // On the terminal and unfinished: the client's observer is inside this
    // CSI until the program ends it, which it cannot until the fifo goes.
    c.wait_for("\x1b[1;31", T);
    remote.cut_link();
    c.wait_for("\x1b[22;0t", T);
    // The whole first status line, bracketed: ST before it, the sequence
    // again after it.
    let line = status_line("connection lost — reconnecting now (Ctrl-] Ctrl-] d to detach)");
    let want = format!("\x1b[1;31\x1b\\{line}\x1b[1;31");
    let text = c.text();
    assert!(
        text.contains(&want),
        "the status line was not written over the program's CSI:\n{:?}",
        &text[text.find("ready").unwrap_or(0)..]
    );
    // And after the resume the program's `m` completes that colour rather
    // than printing as an `m`: the last thing the client wrote was the
    // status line being taken away, which hands the sequence back.
    c.wait_resumed();
    release_fifo(&gate);
    c.wait_for("RED", T);
    let text = c.text();
    assert!(
        text.contains("\x1b8\x1b[1;31mRED"),
        "the program's colour did not survive the status line:\n{:?}",
        &text[text.rfind("\x1b[23;0t").unwrap_or(0)..]
    );
}

/// acs-p4u, the other half of the rule: a sequence acs cannot hand back is
/// still **ended** rather than written into.
///
/// The terminal may already have acted on the body of an OSC, a DCS or an
/// APC — a DCS is passed through as it arrives — so acs cannot write one
/// again; and ending one is what makes its own line readable at all, since
/// a terminal that takes ESC as part of the string would otherwise swallow
/// the title, the status line and all as the body of the program's.
///
/// What is given up is the rest of the program's string, which arrives on
/// the resume and is printed as text. That is the accepted cost, and this
/// test is where it is visible.
#[test]
fn the_status_line_ends_a_string_it_cannot_give_back() {
    let remote = Remote::installed();
    let gate = remote.root.path().join("osc-gate");
    // A window title, split: the ST that ends it never comes in time.
    let prog = stopped_mid_sequence(&gate, "\\033]2;half a tit", "le\\033\\\\DONE");
    let mut c = start(&remote, "osc", &prog, &no_redraw());
    c.wait_for("ready", T);
    c.wait_for("\x1b]2;half a tit", T);
    remote.cut_link();
    c.wait_for("\x1b[22;0t", T);
    let line = status_line("connection lost — reconnecting now (Ctrl-] Ctrl-] d to detach)");
    let text = c.text();
    assert!(
        text.contains(&format!("half a tit\x1b\\{line}")),
        "acs's own title was written inside the program's:\n{:?}",
        &text[text.find("ready").unwrap_or(0)..]
    );
    // Nothing re-opens it: the status line is followed by the program's
    // stream, `le` and all, as printable text.
    c.wait_resumed();
    release_fifo(&gate);
    c.wait_for("DONE", T);
    let text = c.text();
    let tail = &text[text.rfind("\x1b[23;0t").unwrap()..];
    assert!(
        !tail.contains("\x1b]2;half"),
        "the string was re-opened: {tail:?}"
    );
}

// ---- the helper that says whether anything was lost (acs-2dc) ---------------

/// `#1#…#n#` as [`TICKER`] prints them.
fn ticks(from: u64, to: u64) -> String {
    (from..=to).map(|i| format!("#{i}#\r\n")).collect()
}

/// An `acs: …` note, as the client writes one to fd 2 (`src/client.rs`).
const NOTE: &str = "acs: network hint: still on 192.168.1.5/24 — not a change\r\n";

/// The status line the client draws while it is redialling, byte for byte
/// as `src/reconnect.rs` writes it: a window title **and** a reverse-video
/// line, each carrying the word `acs:`, and only the second of them inside
/// the save/restore span.
fn status_line(msg: &str) -> String {
    format!(
        "\x1b[22;0t\x1b]2;acs: devbox — {msg}\x07\
         \x1b7\x1b[24;1H\x1b[2K\x1b[7macs: {msg}\x1b[0m\x1b8"
    )
}

/// The message an assertion failed with.
///
/// The panic is caught, not silenced: its own report goes to this test's
/// captured output, where it is shown only if the test itself fails.
fn failure(f: impl FnOnce() + std::panic::UnwindSafe) -> String {
    let e = std::panic::catch_unwind(f).expect_err("that should have failed");
    match e.downcast::<String>() {
        Ok(s) => *s,
        Err(e) => (*e.downcast::<&str>().unwrap()).to_string(),
    }
}

/// [`numbers`] reads through everything the *client* wrote into the
/// program's stream, because none of it lost a byte: the status line's
/// save/restore span, and an `acs: …` note, which lands wherever the
/// stream has got to — and every byte of a plain-ASCII `#175#` is a
/// boundary, so acs-z22's hold does not keep one out of the middle of a
/// number.
#[test]
fn numbers_reads_through_what_the_client_wrote() {
    // Nothing in the way.
    assert_eq!(numbers(&ticks(1, 3)), [1, 2, 3]);
    // A status line drawn in the middle of the `2`.
    assert_eq!(
        numbers("#1#\r\n#\x1b7reconnecting in 2s\x1b82#\r\n#3#\r\n"),
        [1, 2, 3]
    );
    // A note written between the `#17` and the `4#`.
    assert_eq!(
        numbers(&format!("#173#\r\n#17{NOTE}4#\r\n#175#\r\n")),
        [173, 174, 175]
    );
    // A note on a line of its own, between two numbers.
    assert_eq!(numbers(&format!("#1#\r\n{NOTE}#2#\r\n")), [1, 2]);
    // The whole status line, which carries the word `acs:` twice: once in
    // its window title, where it is the title's text and not a note at
    // all, and once inside the span. Reading the title as a note swallowed
    // the line and the number behind it — every run of
    // `cut_link_mid_stream_resumes_without_loss` under load reported
    // `20 → 22` (acs-2dc).
    let line = status_line("connection lost — reconnecting now (Ctrl-] Ctrl-] d to detach)");
    assert_eq!(
        numbers(&format!("#20#\r\n{line}#21#\r\n#22#\r\n")),
        [20, 21, 22]
    );
    // And a note behind that title, which is one.
    assert_eq!(
        numbers(&format!("#20#\r\n{line}#2{NOTE}1#\r\n#22#\r\n")),
        [20, 21, 22]
    );
}

/// The snapshot is of a stream that is still being written, so its last
/// bytes are as likely as not to be half of a number. That is output that
/// has not arrived, not output that was lost — and reading it as a number
/// is how acs-ryz's one unexplained failure reported itself, `174 → 17`.
#[test]
fn numbers_leaves_out_what_the_snapshot_cut_in_half() {
    assert_eq!(numbers("#173#\r\n#174#\r\n#17"), [173, 174]);
    assert_eq!(numbers("#173#\r\n#174#\r\n#"), [173, 174]);
    // Cut inside a note, or inside a status line, is the same statement.
    assert_eq!(numbers(&format!("#173#\r\n#17{}", &NOTE[..12])), [173]);
    assert_eq!(numbers("#173#\r\n#17\x1b7reconn"), [173]);
    // And the assertion that reads them is not tripped by it.
    assert_consecutive(&format!("{}#21", ticks(1, 20)));
}

/// What a failure says. Torn output and lost output look identical in the
/// numbers alone, so the failure carries the bytes either side: the reader
/// can see whether the stream steps straight from one number to the next
/// (lost) or has something sitting inside a number (torn).
#[test]
fn a_failure_shows_the_stream_around_the_gap() {
    // Lost: no `#17#` was ever written.
    let lost = ticks(1, 20).replace("#17#\r\n", "");
    let msg = failure(move || assert_consecutive(&lost));
    assert!(msg.contains("around 16 → 18"), "{msg}");
    assert!(msg.contains("#16#\\r\\n#18#"), "{msg}");

    // Torn by something [`numbers`] does not know: the same failure, but
    // the bytes say the `17` is there in two halves and nothing was lost.
    let torn = ticks(1, 20).replace("#17#", "#1\x1b[2K7#");
    let msg = failure(move || assert_consecutive(&torn));
    assert!(msg.contains("around 16 → 18"), "{msg}");
    assert!(msg.contains("#1\\u{1b}[2K7#"), "{msg}");
}
