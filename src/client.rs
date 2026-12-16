//! The local client, `acs <host> [session]` (DESIGN §3, §4.4, §5, §6, §7).
//!
//! One connection is a [`Link`]: the ssh (or test transport) child with its
//! pipes. [`serve`] runs the session over a link until the session ends, the
//! user detaches, or the link is lost.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::process::{Child, ExitCode, Stdio};
use std::time::{Duration, Instant};

use crate::cli::{self, ClientArgs, Connection, Parsed, Target};
use crate::keys::{self, Action, Detector};
use crate::modes::{ModeObserver, Stop};
use crate::outq::OutQueue;
use crate::proto::{self, AttachKind, Decoder, Hello, Marker, MarkerScanner, Mode, Msg, Resume};
use crate::resume::Unacked;
use crate::ssh::{self, Call};
use crate::sys;
use crate::timing::{Phase, Timing};
use crate::title::TitlePrefix;
use crate::tty::{self, RawMode};

const STDIN: RawFd = 0;
const STDOUT: RawFd = 1;

/// Form feed: shells and most full-screen programs repaint on it.
const CTRL_L: u8 = 0x0c;

/// Exit codes besides the session's own (DESIGN §7).
pub mod code {
    pub const DETACHED: u8 = 0;
    pub const ERROR: u8 = 1;
    pub const USAGE: u8 = 2;
    pub const TAKEN_OVER: u8 = 3;
    pub const NO_SESSION: u8 = 4;
    pub const INSTALL_FAILED: u8 = 254;
    pub const UNREACHABLE: u8 = 255;
}

/// Entry point of the client: `args` after the program name, or with
/// `list` (`acs list`, DESIGN §7.3) after that word.
pub fn main(args: &[OsString], list: bool) -> ExitCode {
    let default = std::env::var("ACS_DEFAULT_SESSION").ok();
    let parsed = if list {
        cli::parse_list(args.iter().cloned())
    } else {
        cli::parse(args.iter().cloned(), default.as_deref())
    };
    let parsed = match parsed {
        Ok(p) => p,
        Err(e) => {
            eprintln!("acs: {e}");
            return ExitCode::from(code::USAGE);
        }
    };
    let (mut args, every_alias) = match parsed {
        Parsed::Help => {
            crate::print_out(&format!("{}\n", cli::USAGE));
            return ExitCode::SUCCESS;
        }
        Parsed::Version => {
            crate::print_version();
            return ExitCode::SUCCESS;
        }
        Parsed::Run(a) => (*a, false),
        Parsed::ListAll(a) => (*a, true),
    };
    args.conn.config = match crate::config::Config::load() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("acs: {e}");
            return ExitCode::from(code::USAGE);
        }
    };
    // Before connecting: a newer release found by an earlier check.
    crate::update_check::on_client_start(&args.conn.config);
    // `acs list` in a terminal is the session menu; into a pipe, the table
    // (DESIGN §7.3).
    let menu = sys::isatty(STDIN) && sys::isatty(STDOUT);
    if every_alias {
        return match menu {
            true => ExitCode::from(crate::pick::every_host(&args)),
            false => crate::list::run_all(&args),
        };
    }
    // The master acs keeps for this host, if it may have one: decided once,
    // before anything dials, so every call this client makes agrees about
    // it (acs-9n3). Not decided here for `acs list` over every alias, which
    // asks a dozen hosts at once: it joins a master that answers, in
    // list.rs, and never starts one, which would leave a master on each.
    // The configured forwards join the command line's (acs-odd, DESIGN
    // §7.1) before the master is decided, so a forward that arrives from
    // the configuration hits the same carve-out a `-L` does: a session that
    // forwards anything gets no shared master (acs-9n3).
    // A command run without a terminal runs on pipes (DESIGN §7.7, §5.5):
    // no forwards, and no session to pick.
    let pipe = crate::exec::without_terminal(&args, sys::isatty(STDIN), sys::isatty(STDOUT));
    if pipe {
        if let Err(e) = crate::exec::prepare(&mut args) {
            eprintln!("acs: {e}");
            return ExitCode::from(code::USAGE);
        }
    } else {
        prepare_session(&mut args);
    }
    let name = args.conn.transport.destination.clone();
    let mut timing = Timing::start(args.conn.verbose > 0, "first connection");
    if let Err(e) = resolve_alias(&mut args.conn, &name) {
        eprintln!("acs: {e}");
        // Persisting (DESIGN §5.3): wait until one of its hosts answers.
        if args.list || !persist(&args) {
            return ExitCode::from(code::UNREACHABLE);
        }
        wait_for_host(&mut args, &name);
    }
    if args.conn.alias.is_some() {
        timing.mark(Phase::AliasResolved);
    }
    if args.list && !menu {
        return crate::list::run(&args);
    }
    // Made before the first dial, so a change while it waits is seen
    // (acs-xo1), and the one watcher the whole client keeps.
    let netwatch = crate::netwatch::NetWatch::new(args.conn.verbose > 0);
    // On pipes there is no menu: a session of its own (DESIGN §5.5).
    if pipe {
        return ExitCode::from(run(args, None, timing, netwatch));
    }
    // No session named: pick one on the host just resolved (DESIGN §4.4),
    // over the connection the session then uses.
    let always = args.list;
    loop {
        match crate::pick::choose(&mut args, always, &mut timing, netwatch.as_ref()) {
            Ok(picked) => return ExitCode::from(run(args, picked, timing, netwatch)),
            // The host could not be reached for the menu: persisting, wait
            // until it answers a ping, then ask again.
            Err(code::UNREACHABLE) if !args.list && persist(&args) => {
                wait_for_host(&mut args, &name)
            }
            Err(c) => return ExitCode::from(c),
        }
    }
}

/// Ready a session's transport before anything dials: the configured
/// forwards join the command line's (acs-odd), then the shared-master
/// decision is taken (acs-9n3) — in that order, so a configured forward
/// vetoes the master as a `-L` does. `args.conn.transport.destination` must
/// still be the name typed (the alias, not the host it resolves to).
/// Shared by `acs <host>` and the session picked from the every-host menu
/// (acs-x5wd), which must not differ.
pub(crate) fn prepare_session(args: &mut ClientArgs) {
    apply_local_forwards(args);
    let decided = crate::mux::configure(&mut args.conn.transport);
    if args.conn.verbose > 0 {
        note(&decided);
    }
}

/// Add the configuration's `local_forwards` (DESIGN §7.1, §7.2) to the
/// transport's `-L` list (acs-odd): the alias's own setting, else the global
/// one, **merged** with what the command line gave rather than replacing it
/// — `-L` is already repeatable and ssh adds repeated forwards up, so the
/// command line naming one is no reason to drop a standing one. `-L none`
/// drops them all for this run, and an alias whose own `local_forwards` is
/// `none` drops the global list for good. A spec the command line already
/// gave is not added twice: ssh would bind the port once and warn about the
/// other.
///
/// Called before [`crate::mux::configure`], so a forward that arrives from
/// the configuration hits the same carve-out a command-line one does — a
/// session that forwards anything gets no shared ssh master (acs-9n3),
/// because a master's forward outlives the session.
fn apply_local_forwards(args: &mut ClientArgs) {
    if args.no_configured_forwards {
        return;
    }
    let name = args.conn.transport.destination.clone();
    let setting = args.conn.config.local_forwards_for(Some(&name));
    let at = setting
        .origin
        .as_ref()
        .map(|o| o.to_string())
        .unwrap_or_default();
    let add: Vec<String> = setting
        .value
        .iter()
        .filter(|s| !args.conn.transport.local_forwards.contains(s))
        .cloned()
        .collect();
    if add.is_empty() {
        return;
    }
    if args.conn.verbose > 0 {
        note(&format!("{name}: local_forwards {} ({at})", add.join(", ")));
    }
    args.conn.transport.local_forwards.extend(add);
}

/// Whether a lost host is waited for (DESIGN §5.3): `--persist`, then
/// `ACS_PERSIST`, then the setting of the alias's entry in use, the
/// alias's, the global one.
pub(crate) fn persist(args: &ClientArgs) -> bool {
    if args.persist {
        return true;
    }
    let alias = alias_of(&args.conn);
    let entry = alias
        .zip(args.conn.entry)
        .and_then(|(a, i)| a.entries.get(i));
    env_switch(
        std::env::var("ACS_PERSIST").ok().as_deref(),
        args.conn.config.persist_for(alias, entry).value,
    )
}

/// How often a lost host is pinged while it is waited for: the alias's
/// `reachability_interval`, else the global one.
pub(crate) fn reachability_interval(args: &ClientArgs) -> Duration {
    args.conn
        .config
        .reachability_interval_for(alias_of(&args.conn))
        .value
}

/// The alias `conn` goes through, resolved or not yet: `[user@]<alias>` as
/// given.
pub(crate) fn alias_of(conn: &Connection) -> Option<&crate::config::Alias> {
    let name = conn.alias.as_deref().unwrap_or(&conn.transport.destination);
    conn.config.alias(crate::alias::split_user(name).1)
}

/// The waits between the ping gate's pings (DESIGN §5.3, acs-vxg): every
/// second (`ACS_PERSIST_FAST_MS`) for the first 30 of them after a loss,
/// then every `reachability_interval` — a host back in seconds is dialled
/// within one, and a long outage costs no more pings than it did. Never
/// slower than `reachability_interval` itself.
pub(crate) struct PingSteps {
    fast: Duration,
    every: Duration,
    since: Instant,
}

impl PingSteps {
    pub(crate) fn new(every: Duration) -> Self {
        let fast = sys::env_ms("ACS_PERSIST_FAST_MS", 1000);
        PingSteps {
            fast: fast.min(every),
            every,
            since: Instant::now(),
        }
    }

    /// The wait before the next ping.
    pub(crate) fn next(&self) -> Duration {
        match self.since.elapsed() < self.fast * 30 {
            true => self.fast,
            false => self.every,
        }
    }

    /// Start the fast pings over: a new network is a fresh loss.
    pub(crate) fn restart(&mut self) {
        self.since = Instant::now();
    }

    /// "every 1s at first, then 5s", for the status line.
    pub(crate) fn describe(&self) -> String {
        let f = crate::config::format_timeout;
        match self.fast == self.every {
            true => format!("every {}", f(self.every)),
            false => format!("every {} at first, then {}", f(self.fast), f(self.every)),
        }
    }
}

/// Before any session: wait, pinging as [`PingSteps`] says, until the host
/// `name` stands for answers — an alias's hosts as resolving pings them (and
/// then points `args` at the one that answered), a plain host itself. Ctrl-C
/// gives up. A host that cannot be pinged (an alias whose hosts all have
/// `reachability_check: false`) is just waited for once.
pub(crate) fn wait_for_host(args: &mut ClientArgs, name: &str) {
    let steps = PingSteps::new(reachability_interval(args));
    note(&format!(
        "waiting for {} to answer a ping, {} (Ctrl-C gives up)",
        args.conn.host_name(),
        steps.describe()
    ));
    loop {
        std::thread::sleep(steps.next());
        if host_answers(args, name).unwrap_or(true) {
            return;
        }
    }
}

/// Whether the host `name` stands for answers a ping now: an alias is
/// resolved again, pinging its hosts (and `args` then point at the one that
/// answered); a plain host is pinged. `None` when it cannot be pinged: an
/// alias whose hosts all have `reachability_check: false`.
pub(crate) fn host_answers(args: &mut ClientArgs, name: &str) -> Option<bool> {
    let alias_name = crate::alias::split_user(name).1;
    match args.conn.config.alias(alias_name) {
        Some(a) if a.entries.iter().all(|e| !e.reachability_check) => None,
        Some(_) => Some(resolve_alias(&mut args.conn, name).is_ok()),
        None => {
            let host = crate::alias::split_user(&args.conn.transport.destination).1;
            let timeout = args.conn.config.reachability_timeout.value;
            Some(crate::alias::ping(host, timeout))
        }
    }
}

/// A session connection already open and past its marker: the pick's
/// (DESIGN §4.4), which the attach goes on over. `rest` is what arrived
/// after the pick's last frame. `greeted` is the terminal size of the HELLO
/// the proxy has already attached, the one that went ahead with the dial
/// when nothing was detached (acs-xvg); `None` when the HELLO is still owed.
pub struct Picked {
    pub link: Link,
    pub rest: Vec<u8>,
    pub greeted: Option<proto::WinSize>,
}

/// If `name` is an alias, or `user@<alias>`, point the transport at the host
/// it stands for now, with that entry's key (DESIGN §7.3); with `-v`, say
/// which entry was chosen and why. `name` is kept as given, so a redial
/// resolves it the same way.
pub fn resolve_alias(conn: &mut Connection, name: &str) -> Result<(), String> {
    let verbose = conn.verbose > 0;
    // The entry used last on these networks goes first (acs-zpj); asked
    // only for an alias, since it reads this machine's interfaces.
    let memory = conn
        .config
        .alias(crate::alias::split_user(name).1)
        .and_then(|_| crate::alias_memory::Memory::system());
    // `reachability_tcp`'s `ssh -G` sees what the dial will: `--ssh` and
    // the command line's -p/-F/-J/-o/-i (acs-nhrq).
    let mut ssh = vec![conn.transport.ssh.clone()];
    ssh.extend(conn.transport.user_opts.iter().cloned());
    let entry = crate::alias::resolve_remembering(
        name,
        &conn.config,
        std::sync::Arc::new(crate::alias::ping),
        &crate::netmatch::system,
        memory.as_ref(),
        &ssh,
        conn.knock.as_ref(),
        &mut |m| {
            if verbose {
                note(&m)
            }
        },
    )?;
    if let Some(e) = entry {
        conn.alias = Some(name.to_string());
        conn.entry = alias_of(conn).and_then(|a| {
            a.entries
                .iter()
                .position(|x| x.origin == e.origin && x.host == e.host)
        });
        conn.transport.destination = e.destination();
        conn.transport.identity_file = e
            .identity_file
            .as_ref()
            .map(|s| crate::config::expand_home(&s.value));
        conn.transport.knock = knock_for(conn.knock.as_ref(), &e);
        // `tunnel_via`'s jump chain, chosen afresh on every resolve, so a
        // redial goes through whichever jump host answers now (acs-s9hl).
        conn.transport.jump = e.jump.clone();
        // The command line's own proxy replaces it, and says so itself.
        if let (true, Some(j), false) = (verbose, &e.jump, conn.transport.user_proxy()) {
            note(&format!("{name}: ssh -J {j}"));
        }
        if let (true, Some(key)) = (verbose, &e.identity_file) {
            let at = key
                .origin
                .as_ref()
                .map(|o| o.to_string())
                .unwrap_or_default();
            if conn.transport.user_identity() {
                note(&format!(
                    "{name}: the key given on the command line replaces identity_file {} ({at})",
                    key.value
                ));
            } else {
                note(&format!("{name}: identity_file {} ({at})", key.value));
            }
        }
    }
    Ok(())
}

/// The knock a dial to the chosen alias entry sends (KNOCK_DESIGN §6):
/// the command line's choice, `--knock none` included, over the entry's
/// own, which [`crate::alias::resolve`] has already put over its alias's.
fn knock_for(
    cli: Option<&Option<crate::knock::Knock>>,
    entry: &crate::config::HostEntry,
) -> Option<crate::knock::Knock> {
    match cli {
        Some(k) => k.clone(),
        None => entry.knock.as_ref().and_then(|s| s.value.clone()),
    }
}

/// Who we are, for the master's takeover decisions (DESIGN §4.5).
///
/// Bounded and control-free before it leaves (acs-ovq): this ends up in
/// another person's terminal, in `acs list` and in the session's trail.
/// The master holds it to the same rule on the way in — this side is a
/// courtesy, not the check.
pub fn identity() -> String {
    let set = std::env::var("ACS_IDENTITY")
        .ok()
        .map(|s| crate::safe::display_max(s.trim(), 128))
        .filter(|s| !s.is_empty());
    set.unwrap_or_else(|| {
        let user = sys::user_name(sys::getuid()).unwrap_or_else(|| "user".into());
        crate::safe::display_max(&format!("{user}@{}", sys::hostname()), 128)
    })
}

/// The command key and its window (DESIGN §6.1). `ACS_ESCAPE_TIMEOUT_MS` is
/// the one window setting: it sets the gap allowed between the two presses,
/// and `keys::Config` reads the window to choose the command key off it too.
pub(crate) fn escape_config() -> keys::Config {
    let mut cfg = keys::Config::default();
    if let Some(k) = std::env::var("ACS_ESCAPE_KEY")
        .ok()
        .and_then(|v| keys::Config::parse_key(&v))
    {
        cfg.byte = k;
    }
    cfg.window_ms = sys::env_or("ACS_ESCAPE_TIMEOUT_MS", cfg.window_ms);
    cfg
}

/// Whether arming command mode rings the bell (DESIGN §6.1).
pub(crate) fn command_bell(config: &crate::config::Config) -> bool {
    env_switch(
        std::env::var("ACS_COMMAND_BELL").ok().as_deref(),
        config.command_bell.value,
    )
}

/// Whether a reconnect sends Ctrl-L (DESIGN §5.2): `ACS_REDRAW_ON_RECONNECT`,
/// then the alias's `redraw_on_reconnect`, then the global one.
pub(crate) fn redraw_on_reconnect(args: &ClientArgs) -> bool {
    env_switch(
        std::env::var("ACS_REDRAW_ON_RECONNECT").ok().as_deref(),
        args.conn
            .config
            .redraw_on_reconnect_for(args.conn.alias.as_deref())
            .value,
    )
}

/// An `ACS_*` switch over the configuration: `0` is off, anything else
/// non-empty on.
fn env_switch(env: Option<&str>, config: bool) -> bool {
    match env {
        Some(v) if !v.is_empty() => v != "0",
        _ => config,
    }
}

/// Print a message on the terminal outside the session's byte stream.
/// Works in raw mode too (explicit `\r\n`).
pub fn note(msg: &str) {
    // Notes carry remote text (a session name, an identity, the message of
    // an ERROR frame), so nothing printed here may steer the terminal
    // (acs-w1z). The message is one line; the cap is generous enough for
    // the longest of them.
    note_max(msg, 4 * crate::safe::MAX_FIELD)
}

/// [`note`] with a cap of its own.
///
/// For a message built entirely from what acs is about to run rather than
/// from anything a remote said: the `-v` line naming the ssh command line
/// carries the whole prelude, which is over a kilobyte since acs-gov, and
/// [`note`]'s cap cut it off in the middle — taking with it the acs
/// arguments at the end, the one part of that line that differs from one
/// dial to the next. Still sanitised, since a destination or a key path
/// comes from a configuration file.
pub fn note_max(msg: &str, max: usize) {
    let msg = crate::safe::display_max(msg, max);
    notes::raise(format!("acs: {msg}\r\n"));
}

/// Where a note may be written (acs-z22).
///
/// Notes go to fd 2 and the session's bytes to fd 1, and under `-v` both
/// land on the same terminal. Nothing in the stream separates them, so a
/// note raised while the program is halfway through an escape sequence, an
/// OSC string or a UTF-8 character is written *into* it: the sequence is
/// split, or the note's own text is swallowed as the body of a title. That
/// is at its worst under `-v`, which is what someone reaches for when
/// something is already wrong.
///
/// The rule is the bell's (DESIGN §6.1): acs may put a byte of its own only
/// at a **boundary** of the output, which the mode observer (§6.4) already
/// knows. So while [`serve`] is relaying — and only then — a note raised
/// with the stream mid-sequence waits, and is written at the first point
/// where [`ModeObserver::at_boundary`] holds again, which is inside the
/// frame that gets there rather than after it.
///
/// What that must not become is a note that is late, lost or out of order:
///
/// - **Nothing outside the frame loop waits.** The gate is open only for
///   the length of a [`serve`] call, and even inside it a note raised with
///   the stream at a boundary — which is where it is between frames, and
///   always before the first one — is written at once. The dial, the
///   offline wait and alias resolution have no frame in flight and are
///   never delayed: a note about a dial that is still hanging is worth
///   nothing after the dial has finished.
/// - **Order is kept.** Held notes queue oldest-first and are written in
///   that order, ahead of anything raised after the boundary.
/// - **The boundary is the stream's, not the frame's.** A frame is not an
///   atom of the program's output — a sequence is split across two of them
///   precisely because the host framed it that way — so the writer looks
///   for the first boundary *inside* the next frame and puts the notes
///   there, as it splices the bell. Waiting for a frame that happens to
///   end at a boundary would leave a note behind steady output for as long
///   as the output lasts.
/// - **A quiet session cannot swallow one.** A program that stops
///   mid-sequence, or a link that dies there, would otherwise hold a note
///   for ever. The wait is bounded by `ACS_NOTE_HOLD_MS` (500 ms), after
///   which the note is written anyway, and leaving [`serve`] flushes
///   what is left whatever the stream was doing — each of them *over* the
///   open sequence, as below.
/// - **Outside the frame loop nothing lands inside a sequence either**
///   (acs-ysx). Every note goes through [`raise`], and the terminal's
///   stream is known here for as long as the client runs, not only while
///   [`serve`] relays: [`stream`] is told after every frame and whenever
///   the observer is cleared or resynced. A note written with the stream
///   open — mid-outage, after the status line has put the terminal back
///   inside the program's CSI — ends the sequence first and re-opens it
///   after, the way the status line does ([`write_over_stream`]). A note
///   added mid-outage therefore needs no knowledge of terminal state, and
///   [`write_over_stream`] and [`leave`] assert that what is known here is
///   what the observer says.
mod notes {
    use std::cell::{Cell, RefCell};

    use crate::modes::ModeObserver;
    use crate::sys;

    /// How long a note waits for the stream to reach a boundary before it
    /// is written anyway (`ACS_NOTE_HOLD_MS`). Long enough for the rest of
    /// a sequence a frame boundary cut in half to arrive over a slow link;
    /// short enough that a diagnostic is never lost for long.
    fn hold_ms() -> u64 {
        sys::env_or("ACS_NOTE_HOLD_MS", 500)
    }

    thread_local! {
        /// Open while the frame loop is relaying; `None` everywhere else,
        /// where every note goes straight out.
        static GATE: RefCell<Option<Gate>> = const { RefCell::new(None) };
        /// Where the program's stream left the terminal: `None` at a
        /// boundary, otherwise the bytes that re-open what it left
        /// unfinished (empty where that cannot be done). Kept across the
        /// gate, since the terminal stays where the last frame left it.
        static OPEN: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
        /// How many notes have been written, so the status line knows one
        /// may have scrolled it off its row.
        static WRITTEN: Cell<u64> = const { Cell::new(0) };
        /// `Some` while a redial has handed ssh the terminal ([`hand_over`],
        /// acs-esyy): every note raised meanwhile waits here, oldest first.
        static ASIDE: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
        /// Where notes go in this crate's own tests, in place of fd 2.
        #[cfg(test)]
        static SINK: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
    }

    #[derive(Default)]
    struct Gate {
        /// Notes waiting for the boundary, oldest first.
        held: Vec<String>,
        /// When the oldest of them started waiting.
        since: u64,
    }

    /// The frame loop is relaying: notes raised mid-sequence wait. Dropping
    /// it writes whatever is still held and hands the terminal back.
    pub struct Relaying(());

    impl Relaying {
        pub fn open() -> Relaying {
            GATE.with(|g| *g.borrow_mut() = Some(Gate::default()));
            Relaying(())
        }
    }

    impl Drop for Relaying {
        fn drop(&mut self) {
            flush();
            GATE.with(|g| *g.borrow_mut() = None);
        }
    }

    /// ssh has the terminal for a prompt (acs-esyy): until [`take_back`],
    /// notes are held rather than written into the prompt's line. A `-v`
    /// trace of the network watcher or a dial phase is worth reading, so
    /// none is dropped; the dial is bounded by its timeout, and so is what
    /// waits.
    pub fn hand_over() {
        ASIDE.with(|a| {
            a.borrow_mut().get_or_insert_with(Vec::new);
        });
    }

    /// The terminal is acs's again: what was held during [`hand_over`] is
    /// written now, in the order it was raised.
    pub fn take_back() {
        let held = ASIDE.with(|a| a.borrow_mut().take()).unwrap_or_default();
        for line in held {
            raise(line);
        }
    }

    /// Print `line`, or hold it if the program's stream is mid-sequence or
    /// ssh has the terminal.
    pub fn raise(line: String) {
        let Some(line) = ASIDE.with(|a| match a.borrow_mut().as_mut() {
            Some(held) => {
                held.push(line);
                None
            }
            None => Some(line),
        }) else {
            return;
        };
        let straight_out = GATE.with(|g| {
            let mut g = g.borrow_mut();
            match g.as_mut() {
                Some(gate) if open() => {
                    if gate.held.is_empty() {
                        gate.since = sys::now_ms();
                    }
                    gate.held.push(line);
                    None
                }
                _ => Some(line),
            }
        });
        if let Some(line) = straight_out {
            write(&line);
        }
    }

    /// Whether anything is waiting for a boundary, so the writer knows to
    /// look for one inside the frame it is about to write.
    pub fn waiting() -> bool {
        GATE.with(|g| {
            g.borrow()
                .as_ref()
                .is_some_and(|gate| !gate.held.is_empty())
        })
    }

    /// The last frame written left the terminal inside a sequence or a
    /// character: a note written now would land in the middle of it.
    fn open() -> bool {
        OPEN.with(|s| s.borrow().is_some())
    }

    /// What [`OPEN`] should hold for `o`.
    fn open_in(o: &ModeObserver) -> Option<Vec<u8>> {
        (!o.at_boundary()).then(|| o.reopen_sequence().unwrap_or_default())
    }

    /// Where the program's stream stands, after a frame was written to the
    /// terminal or the observer was cleared or resynced. A boundary
    /// releases what was held for it.
    pub fn stream(o: &ModeObserver) {
        let at = o.at_boundary();
        OPEN.with(|s| *s.borrow_mut() = open_in(o));
        let release = at && waiting();
        if release {
            flush();
        }
    }

    /// Whether what is known here is where `o` says the stream is: false
    /// means the observer moved without [`stream`] being told, and a note
    /// would be written blind.
    pub fn agrees(o: &ModeObserver) -> bool {
        OPEN.with(|s| *s.borrow() == open_in(o))
    }

    /// How many notes have been written so far.
    pub fn count() -> u64 {
        WRITTEN.with(Cell::get)
    }

    /// When the oldest held note is written whatever the stream is doing.
    pub fn deadline() -> Option<u64> {
        GATE.with(|g| {
            g.borrow()
                .as_ref()
                .filter(|gate| !gate.held.is_empty())
                .map(|gate| gate.since + hold_ms())
        })
    }

    /// Write the held notes if they have waited long enough: the program
    /// stopped mid-sequence, or the bytes that would finish it are not
    /// coming.
    pub fn flush_due(now: u64) {
        if deadline().is_some_and(|d| now >= d) {
            flush();
        }
    }

    fn flush() {
        let held = GATE.with(|g| {
            let mut g = g.borrow_mut();
            g.as_mut()
                .map(|gate| std::mem::take(&mut gate.held))
                .unwrap_or_default()
        });
        for line in &held {
            write(line);
        }
    }

    /// Write one note: over the program's open sequence when there is one
    /// (`ST` before it on the stream's fd, the sequence again after), so
    /// neither swallows the other.
    fn write(line: &str) {
        WRITTEN.with(|n| n.set(n.get() + 1));
        let open = OPEN.with(|s| s.borrow().clone());
        #[cfg(test)]
        {
            let captured = SINK.with(|s| match s.borrow_mut().as_mut() {
                Some(lines) => {
                    lines.push(match &open {
                        Some(reopen) => {
                            format!("\x1b\\{line}{}", String::from_utf8_lossy(reopen))
                        }
                        None => line.to_string(),
                    });
                    true
                }
                None => false,
            });
            if captured {
                return;
            }
        }
        let Some(reopen) = open else {
            let _ = sys::write_all(2, line.as_bytes());
            return;
        };
        let _ = sys::write_all(1, b"\x1b\\");
        let _ = sys::write_all(2, line.as_bytes());
        let _ = sys::write_all(1, &reopen);
    }

    /// Collect this thread's notes instead of printing them.
    #[cfg(test)]
    pub fn capture() {
        SINK.with(|s| *s.borrow_mut() = Some(Vec::new()));
    }

    /// The notes written since the last call.
    #[cfg(test)]
    pub fn written() -> Vec<String> {
        SINK.with(|s| {
            s.borrow_mut()
                .as_mut()
                .map(std::mem::take)
                .expect("capture() first")
        })
    }
}

/// The note sink, for the crate's own tests outside this module
/// (`timing.rs` asserts the phase lines it raises).
#[cfg(test)]
pub(crate) use notes::{capture as capture_notes, written as captured_notes};

// ---- links -----------------------------------------------------------------

/// One connection to the remote: the transport child and its pipes.
pub struct Link {
    child: Child,
    to: OwnedFd,
    from: OwnedFd,
    /// Frames for the host that have not been written yet: the HELLO
    /// [`dial`] could not fit into the transport's stdin pipe in one go,
    /// or the one a link the session menu opened still owes (DESIGN §5.3).
    /// [`serve`] takes them as the first thing it writes, so nothing can
    /// overtake them.
    pending: Vec<u8>,
    /// Whether this connection is a channel on the master acs keeps for
    /// the host (`mux.rs`). Only such a link can take the master down with
    /// it when it dies, and only for the endings [`LinkEnd`] blames on the
    /// connection rather than on the channel.
    pub muxed: bool,
}

impl Link {
    /// The pipe carrying the remote's output.
    pub fn from_fd(&self) -> &OwnedFd {
        &self.from
    }

    /// The pipe carrying our input to the remote.
    pub fn to_fd(&self) -> &OwnedFd {
        &self.to
    }

    pub fn close(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// What [`dial`] could not write yet: the menu's connection writes it
    /// itself, ahead of its own frames (acs-xvg).
    pub(crate) fn take_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }

    /// Hand bytes still owed back for [`serve`] to write first.
    pub(crate) fn set_pending(&mut self, pending: Vec<u8>) {
        self.pending = pending;
    }

    /// What EOF on the link says, from how ssh exited (acs-b4f, DESIGN
    /// §7.1). OpenSSH exits 255 for its own failure — the connection, or
    /// a master that went — and with the remote command's status
    /// otherwise, which is our channel ending on a connection still up.
    ///
    /// Only a channel on the master asks: nothing else has a master to
    /// keep, and a redial (never muxed) must go at once (acs-iyq). The
    /// wait is [`REAP_BOUND`]; an ssh that has not exited by then, or
    /// that a signal ended, is the connection, as before this rule.
    fn eof(&mut self) -> LinkEnd {
        self.eof_within(REAP_BOUND)
    }

    /// [`Link::eof`] with the wait given: the tests pass a bound no busy
    /// machine reaches, so an ssh that exits is never read as one still
    /// running (acs-cgvc).
    fn eof_within(&mut self, bound: Duration) -> LinkEnd {
        let until = Instant::now() + bound;
        while self.muxed {
            match self.child.try_wait() {
                Ok(Some(s)) if s.code().is_some_and(|c| c != 255) => return LinkEnd::Exited,
                Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(5)),
                _ => break,
            }
        }
        LinkEnd::Transport
    }
}

/// How long EOF on a channel waits for its ssh to exit ([`Link::eof`]).
/// A mux client exits as soon as its master hands it the channel's status,
/// a moment after the EOF; 100 ms is far more than that on any machine,
/// and well under the handshake the redial that follows pays anyway.
const REAP_BOUND: Duration = Duration::from_millis(100);

/// How long a fresh connection may take to answer: to print its marker,
/// and then to WELCOME us (DESIGN §5.3). One the user is in front of may
/// wait on a password or a key touch, so it gets two minutes; a `batch` one
/// (`acs list`, the menu's hosts) cannot prompt, and gets the redial's 30 s.
/// `ACS_DIAL_TIMEOUT_MS` sets both — but not [`redial_timeout`], which is
/// a knob of its own so that shortening it leaves the first connection's
/// two minutes alone (acs-p46).
pub fn answer_timeout(batch: bool) -> Duration {
    let default = if batch { 30_000 } else { 120_000 };
    sys::env_ms("ACS_DIAL_TIMEOUT_MS", default)
}

/// How long a redial after a lost link may take to answer, marker and
/// WELCOME (`ACS_REDIAL_TIMEOUT_MS`, DESIGN §5.3): shorter than a first
/// connection's, because a host that accepted the connection and then went
/// quiet must hand back to the backoff wait, where the command keys work.
pub fn redial_timeout() -> Duration {
    sys::env_ms("ACS_REDIAL_TIMEOUT_MS", 30_000)
}

/// When a dial spawned at `started` with `timeout` is given up on, ssh
/// having taken the terminal for a prompt at `handed_at`, if it has
/// (acs-u904, DESIGN §5.3). A prompt is a person answering: from the
/// hand-off they get `prompt` — the first connection's two minutes — so a
/// redial's 30 s, counted from the spawn, no longer kills ssh under a
/// password half-typed. Bounded still, never cut short: a prompt nobody
/// answers ends the dial, and the client goes back to its backoff wait, the
/// way out of a hung prompt that does not end acs.
fn dial_deadline(
    started: Instant,
    timeout: Duration,
    handed_at: Option<Instant>,
    prompt: Duration,
) -> Instant {
    let own = started + timeout;
    match handed_at {
        Some(at) => own.max(at + prompt),
        None => own,
    }
}

/// The command keys through a redial (acs-8ax, DESIGN §5.2).
///
/// ssh runs in a process group of its own, in the background of the
/// terminal, so stdin is acs's to read until ssh reaches for the terminal
/// to ask for something. The kernel stops a background process that sets
/// the terminal's modes or reads from it — `SIGTTOU`, `SIGTTIN`, sent to
/// its whole group, so a ProxyCommand's own ssh stops the transport too —
/// and that stop is the hand-off: the terminal goes back to its cooked
/// settings, ssh's group is made the foreground and continued, and stdin
/// is ssh's for the rest of the dial. Nothing ssh asks for can be read by
/// acs, because ssh cannot write its prompt before the stop.
pub(crate) struct DialKeys<'a> {
    state: &'a mut State,
    raw: &'a mut RawMode,
    /// ssh has the terminal.
    handed: bool,
    /// The user left during the dial, and how.
    left: Option<Left>,
}

#[derive(Clone, Copy)]
enum Left {
    /// `Ctrl-] Ctrl-] d`, or the terminal went away.
    Detach,
    /// The interrupt key: as it would in the cooked terminal, it ends acs.
    Interrupt,
}

impl DialKeys<'_> {
    /// One look at the dial, after a poll in which stdin was `readable`:
    /// hand the terminal over if ssh stopped for it, otherwise read the
    /// keys. `true` when the user left.
    fn step(&mut self, pid: i32, readable: bool) -> bool {
        if sys::stopped(pid) {
            if !self.handed {
                // The prompt is not the program's stream: the sequence
                // that stream left open is ended, not re-opened the way
                // the status line re-opens it, or the prompt's first bytes
                // finish it (acs-2m14); and the program's input modes go
                // off, bracketed paste above all, or a pasted password
                // reaches ssh inside the markers (acs-9t7p). A resuming
                // WELCOME gives both back.
                let mut off = self.state.observer.suspend_sequence();
                off.extend_from_slice(&self.state.observer.prompt_reset());
                if !off.is_empty() {
                    let _ = sys::write_all(STDOUT, &off);
                }
                notes::stream(&self.state.observer);
                // Nor do acs's own lines go into the prompt — a `-v`
                // network trace read `Password: acs: network: …` —
                // until `finish` has the terminal back (acs-esyy).
                notes::hand_over();
                let _ = self.raw.suspend();
                let _ = sys::tcsetpgrp(STDIN, pid);
                self.handed = true;
            }
            // Again after the hand-off only for a Ctrl-Z at ssh's prompt,
            // which would otherwise leave the dial stopped until it timed
            // out.
            let _ = sys::kill(-pid, libc::SIGCONT);
            return false;
        }
        if self.handed {
            return false;
        }
        let now = sys::now_ms();
        let was = self.state.detector.armed();
        let mut buf = [0u8; 256];
        let o = match readable {
            true => match sys::read(STDIN, &mut buf) {
                Ok(n) if n > 0 => self.state.detector.feed(&buf[..n], now),
                _ => {
                    self.left = Some(Left::Detach);
                    return true;
                }
            },
            false => self.state.detector.tick(now),
        };
        follow_detector(self.state, was);
        // Everything else typed into the dial is dropped (DESIGN §5.2).
        if crate::tty::has_interrupt(&o.forward, self.raw.intr()) {
            self.left = Some(Left::Interrupt);
        }
        match o.action {
            Some(Action::Detach) => self.left = Some(Left::Detach),
            Some(Action::Exit) => crate::reconnect::show_status(
                self.state,
                "ending the session needs the connection — Ctrl-] Ctrl-] d detaches instead",
            ),
            None => {}
        }
        self.left.is_some()
    }

    /// The terminal back as a dial without the keys leaves it: acs's again,
    /// and cooked until the `WELCOME` — and the notes held while ssh had
    /// it written.
    fn finish(&mut self) {
        if self.handed {
            let _ = sys::tcsetpgrp(STDIN, sys::getpgrp());
        }
        let _ = self.raw.suspend();
        notes::take_back();
    }
}

/// Start the transport running `remote` and wait, at most `timeout`, for
/// the marker line; `timing` is told when ssh is spawned and the marker
/// seen.
///
/// `first` goes into the transport's stdin the moment it is spawned,
/// before the marker is awaited (DESIGN §5.3, acs-trw): the remote side
/// reads nothing until it has printed the marker, so a HELLO left waiting
/// in the pipe saves a round trip on every dial and redial. Whatever does
/// not fit stays in [`Link::pending`] for [`serve`] to write.
///
/// **A master must answer fast or not at all** (acs-9n3). Where this dial
/// would join a master acs already has up, it is given
/// `ACS_CONTROL_FALLBACK_MS` rather than `timeout`: joining costs one
/// round trip, so anything slower is a master whose connection has died
/// without noticing. That one is killed and the dial made again on a
/// connection of its own, with the whole `timeout` — where a password or
/// a key touch may legitimately take a minute.
pub fn dial(
    conn: &Connection,
    call: Call,
    remote: &str,
    timeout: Duration,
    timing: &mut Timing,
    first: Vec<u8>,
) -> io::Result<(Link, Marker)> {
    dial_watching(conn, call, remote, timeout, timing, first, None, None)
}

/// [`dial`], watching this machine's network while it waits (acs-xo1,
/// DESIGN §5.3) and, with `keys`, with the command keys live
/// ([`DialKeys`]). A change that takes away a network the dial may have
/// been made from abandons the dial and makes it again at once, rather
/// than waiting out `timeout` for an answer that went with the address —
/// unless ssh is asking the user something ([`ssh_is_asking`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn dial_watching(
    conn: &Connection,
    call: Call,
    remote: &str,
    timeout: Duration,
    timing: &mut Timing,
    first: Vec<u8>,
    netwatch: Option<&crate::netwatch::NetWatch>,
    mut keys: Option<&mut DialKeys>,
) -> io::Result<(Link, Marker)> {
    loop {
        let w = Watch {
            netwatch,
            keys: keys.as_deref_mut(),
        };
        match dial_sharing(conn, call, remote, timeout, timing, first.clone(), w) {
            Err(e) if moved(&e) => {
                timing.mark(Phase::NetworkMoved);
                if conn.verbose > 0 {
                    note("the network moved under the dial — dialing again");
                }
            }
            r => return r,
        }
    }
}

/// What a dial watches besides its transport.
struct Watch<'w, 'k> {
    netwatch: Option<&'w crate::netwatch::NetWatch>,
    keys: Option<&'w mut DialKeys<'k>>,
}

/// The error a dial abandoned for a network change ends in, and only that
/// one: nothing else in a dial is a `ConnectionAborted`.
fn moved(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::ConnectionAborted
}

/// Whether ssh may be asking the user something on a dial that shares
/// acs's terminal (the cooked one): its password, passphrase and PIN
/// prompts turn the terminal's echo off while they read. A terminal that
/// cannot be asked counts as asking — the side to be wrong on.
fn ssh_is_asking() -> bool {
    sys::tcgetattr(STDIN).map_or(true, |t| t.c_lflag & libc::ECHO == 0)
}

/// acs's own lines kept out of ssh's prompt on a dial that shares acs's
/// cooked terminal (acs-vwny) — the first connection, a redial with no
/// terminal to hand over. There is no hand-off to see, so the hold follows
/// the echo ssh's password, passphrase and PIN prompts turn off: notes
/// wait while it is off and are written as it comes back on, or when the
/// dial ends. Only a terminal seen with its echo off holds — one whose
/// modes cannot be read has no prompt on it to protect, and a `-v` line
/// is worth more on time.
#[derive(Default)]
struct SharedPrompt {
    holding: bool,
}

impl SharedPrompt {
    /// Look at the terminal once, before anything this pass of the dial
    /// may raise.
    fn follow(&mut self) {
        let asking = sys::tcgetattr(STDIN).is_ok_and(|t| t.c_lflag & libc::ECHO == 0);
        if asking == self.holding {
            return;
        }
        match asking {
            true => notes::hand_over(),
            false => notes::take_back(),
        }
        self.holding = asking;
    }
}

impl Drop for SharedPrompt {
    fn drop(&mut self) {
        if self.holding {
            notes::take_back();
        }
    }
}

/// One dial, through acs's shared ssh master where it may (acs-9n3).
fn dial_sharing(
    conn: &Connection,
    call: Call,
    remote: &str,
    timeout: Duration,
    timing: &mut Timing,
    first: Vec<u8>,
    mut w: Watch,
) -> io::Result<(Link, Marker)> {
    if crate::mux::joinable(&conn.transport, call) {
        timing.mark(Phase::MasterChecked);
        let window = timeout.min(crate::mux::fallback_window());
        let joined = Watch {
            netwatch: w.netwatch,
            keys: w.keys.as_deref_mut(),
        };
        match dial_once(
            conn,
            call,
            remote,
            window,
            timing,
            first.clone(),
            joined,
            true,
        ) {
            Ok(x) => return Ok(x),
            // The master's connection was made from the network that went.
            Err(e) if moved(&e) => {
                crate::mux::stop(&conn.transport);
                return Err(e);
            }
            // A master that is up but cannot carry a channel is worse than
            // none: take it down, so the dial below and the next client
            // both make their own connection.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::UnexpectedEof
                ) =>
            {
                note(&format!(
                    "the shared ssh master for {} did not answer within {} s — dialing its own connection",
                    conn.transport.destination,
                    window.as_secs_f32()
                ));
                crate::mux::stop(&conn.transport);
            }
            Err(e) => return Err(e),
        }
    }
    // On a connection of its own — the master was not up, or did not
    // answer and is gone — so this one knocks (KNOCK_DESIGN §3.1).
    dial_once(conn, call, remote, timeout, timing, first, w, false)
}

/// Whether a dial knocks first (KNOCK_DESIGN §3.1): where a knock is
/// configured and the dial opens a TCP connection of its own — every one
/// but a dial `joining` acs's master that answered. A redial never joins
/// one, so it always knocks; a batch call that joins does not, a plain one
/// does; and the fallback after a failed join is no join, so it knocks.
pub(crate) fn dial_knocks(tr: &ssh::Transport, joining: bool) -> bool {
    tr.knock.is_some() && !joining
}

/// A knock that stopped a dial (KNOCK_DESIGN §8), carried in the dial's
/// error so that each caller can tell a configuration that cannot work
/// from a host that cannot be reached.
pub(crate) fn knock_refusal(e: &io::Error) -> Option<&crate::knock::Refusal> {
    e.get_ref()?.downcast_ref()
}

/// Knock before a dial over `tr`, whose route `for_dial` has read: the
/// host knocked, for the hint of §7, or `None` with no knock configured.
/// The lookup gets the alias's `reachability_timeout` (§4.3).
pub(crate) fn knock_before(conn: &Connection, tr: &ssh::Transport) -> io::Result<Option<String>> {
    let Some(k) = &tr.knock else {
        return Ok(None);
    };
    let lookup = alias_of(conn).map_or(conn.config.reachability_timeout.value, |a| {
        conn.config.reachability_timeout_for(a).value
    });
    let verbose = conn.verbose > 0;
    let mut log = |l: String| {
        if verbose {
            note(&l)
        }
    };
    crate::knock::before_dial(k, &tr.destination, tr.route.as_ref(), lookup, &mut log)
        .map(Some)
        .map_err(io::Error::other)
}

/// ssh's stderr on a dial that knocked: passed through to ours as it
/// comes, and watched for the connect failure a knock that did not open
/// the port ends in (KNOCK_DESIGN §7). One shared state, [`SEEN`] and
/// [`DONE`] bits, polled at the end as [`Link::eof`] polls ssh: a channel
/// cost a kilobyte more of the slim build (acs-fode).
struct StderrWatch(std::sync::Arc<std::sync::atomic::AtomicU8>);

/// [`StderrWatch`]'s bits: ssh said it could not connect; its stderr ended.
const SEEN: u8 = 1;
const DONE: u8 = 2;

impl StderrWatch {
    fn new(pipe: std::process::ChildStderr) -> StderrWatch {
        use std::sync::atomic::Ordering::Relaxed;
        let state = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let seen = state.clone();
        let fd = OwnedFd::from(pipe);
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            let mut tail = Vec::new();
            while let Ok(n @ 1..) = sys::read(fd.as_raw_fd(), &mut buf) {
                let _ = sys::write_all(2, &buf[..n]);
                tail.extend_from_slice(&buf[..n]);
                if crate::knock::connect_failed(&tail) {
                    seen.fetch_or(SEEN, Relaxed);
                }
                tail.drain(..tail.len().saturating_sub(64));
            }
            seen.fetch_or(DONE, Relaxed);
        });
        StderrWatch(state)
    }

    /// Whether ssh, now exited, said it could not connect: its last
    /// words are waited for, briefly.
    fn connect_failed(&self) -> bool {
        let until = Instant::now() + REAP_BOUND;
        loop {
            let s = self.0.load(std::sync::atomic::Ordering::Relaxed);
            if s & DONE != 0 || Instant::now() >= until {
                return s & SEEN != 0;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// One dial; with `w.keys`, one whose command keys are live ([`DialKeys`]).
/// `joining`: it goes onto acs's master, which answered, and so opens no
/// connection and does not knock.
#[allow(clippy::too_many_arguments)]
fn dial_once(
    conn: &Connection,
    call: Call,
    remote: &str,
    timeout: Duration,
    timing: &mut Timing,
    first: Vec<u8>,
    w: Watch,
    joining: bool,
) -> io::Result<(Link, Marker)> {
    let Watch { netwatch, mut keys } = w;
    let started = Instant::now();
    let mut deadline = dial_deadline(started, timeout, None, answer_timeout(false));
    // When ssh took the terminal for a prompt, if it has (acs-u904).
    let mut handed_at = None;
    // Asked on every dial, not once: through a proxy the session goes
    // without ssh's ConnectTimeout, and an alias may have moved the
    // destination since the last one (acs-7sti, DESIGN §3). A dial that
    // knocks asks whatever the call, since the knock goes where ssh
    // connects (KNOCK_DESIGN §3.2).
    let knocking = dial_knocks(&conn.transport, joining);
    let transport = conn.transport.for_dial(call, knocking);
    let knocked = match knocking {
        true => knock_before(conn, &transport)?,
        false => None,
    };
    if knocked.is_some() {
        timing.mark(Phase::Knocked);
    }
    let mut cmd = transport.command(call, remote);
    if let Some(k) = keys.as_deref_mut() {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        let _ = k.raw.dialing();
    }
    if conn.verbose > 0 {
        note_max(
            &format!(
                "running {}",
                ssh::display_argv(&transport.argv(call, remote))
            ),
            16 * crate::safe::MAX_FIELD,
        );
    }
    // Watched only after a knock, for its hint; otherwise ssh's own.
    let stderr = match knocked {
        Some(_) => Stdio::piped(),
        None => Stdio::inherit(),
    };
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    let mut child = sys::spawn(&mut cmd).map_err(|e| {
        let argv = transport.argv(call, remote);
        io::Error::new(
            e.kind(),
            format!("cannot run {}: {e}", argv[0].to_string_lossy()),
        )
    })?;
    timing.mark(Phase::SshSpawned);
    let watch = child.stderr.take().map(StderrWatch::new);
    let to: OwnedFd = child.stdin.take().unwrap().into();
    let from: OwnedFd = child.stdout.take().unwrap().into();
    // The first frames, before anything is read back. Non-blocking, so a
    // transport that has not read a byte yet — it has not even connected —
    // cannot stall the dial: what the pipe takes goes now, the rest goes
    // with the first write of the session. A write that fails says nothing
    // the read loop below will not say better.
    let mut pending = OutQueue::from(first);
    if !pending.is_empty() {
        let _ = sys::set_nonblocking(to.as_raw_fd(), true);
        pending.flush(to.as_raw_fd());
        let _ = sys::set_nonblocking(to.as_raw_fd(), false);
        // The greeting's own phase (acs-ftn). Normally the whole of it
        // went, here, before the marker is even awaited — which is the
        // whole of acs-trw, and is what the order of the lines shows. A
        // pipe that took only part of it says so, because `HELLO sent`
        // then comes later and a reader is owed the reason.
        timing.hello(pending.is_empty());
    }
    let mut scanner = MarkerScanner::new();
    let mut buf = [0u8; 4096];
    let pid = child.id() as i32;
    let mut prompt = SharedPrompt::default();
    let marker = loop {
        let mut wait = deadline.saturating_duration_since(Instant::now());
        if let Some(k) = keys.as_deref() {
            // ssh stopping for the terminal is noticed by looking, so the
            // poll never sleeps long.
            wait = wait.min(Duration::from_millis(50));
            if let Some(d) = k.state.detector.deadline() {
                wait = wait.min(Duration::from_millis(d.saturating_sub(sys::now_ms())));
            }
        }
        let stdin = match keys.as_deref() {
            Some(k) if !k.handed => STDIN,
            _ => -1,
        };
        let mut fds = [
            sys::pollfd(from.as_raw_fd(), libc::POLLIN),
            sys::pollfd(stdin, libc::POLLIN),
            sys::pollfd(netwatch.map(|w| w.fd()).unwrap_or(-1), libc::POLLIN),
        ];
        sys::poll(&mut fds, sys::poll_timeout(wait))?;
        // A dial without the keys shares the terminal with ssh: its prompt
        // is seen by the echo it turns off, and acs's lines wait for it
        // (acs-vwny). One with the keys holds them from its hand-off.
        if keys.is_none() {
            prompt.follow();
        }
        if let Some(k) = keys.as_deref_mut() {
            if k.step(pid, fds[1].revents != 0) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::ErrorKind::Interrupted.into());
            }
            if k.handed && handed_at.is_none() {
                handed_at = Some(Instant::now());
                deadline = dial_deadline(started, timeout, handed_at, answer_timeout(false));
            }
        }
        // This machine's network moved while the dial waits (acs-xo1). The
        // drain is unconditional, as in `serve`; a change that only added
        // a network left the dial's own address alone and is dropped, to
        // be offered again (acs-0n8). So is one while ssh asks the user
        // something: killing it would throw away what they are typing.
        // Looked at after `step`, so a stop for the terminal in this very
        // pass is already a hand-off.
        if fds[2].revents != 0 {
            if let Some(change) = netwatch.and_then(|w| w.changed()) {
                let asking = match keys.as_deref() {
                    Some(k) => k.handed,
                    None => ssh_is_asking(),
                };
                if change.removed() && !asking {
                    change.acted();
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "this machine's network moved under the dial",
                    ));
                }
            }
        }
        if fds[0].revents == 0 {
            if Instant::now() < deadline {
                continue;
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "no answer from {} within {} s",
                    conn.transport.destination,
                    deadline.duration_since(started).as_secs_f32()
                ),
            ));
        }
        let n = sys::read(from.as_raw_fd(), &mut buf)?;
        if n == 0 {
            if let Some(noise) = scanner.noise_text().filter(|_| conn.verbose > 0) {
                note(&format!("remote said: {noise}"));
            }
            let status = child.wait().ok();
            // A Ctrl-C at ssh's prompt reached ssh alone, which had the
            // terminal: it ends acs as it did when they shared a group.
            if let Some(k) = keys.as_deref_mut().filter(|k| k.handed) {
                use std::os::unix::process::ExitStatusExt;
                if status.is_some_and(|s| s.signal() == Some(libc::SIGINT)) {
                    k.left = Some(Left::Interrupt);
                    return Err(io::ErrorKind::Interrupted.into());
                }
            }
            // ssh could not connect to a host it was knocked open for: the
            // one question nothing else would let the user ask (§7). Not
            // on every redial attempt, which knocks again anyway.
            if let (Some(target), Some(w)) = (&knocked, &watch) {
                let own = status.is_some_and(|s| s.code() == Some(255));
                if own && call != Call::Redial && w.connect_failed() {
                    note(&crate::knock::hint(target));
                }
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the connection closed before acs started on the remote",
            ));
        }
        if let Some(m) = scanner.push(&buf[..n]) {
            break m;
        }
    };
    timing.mark(match marker {
        Marker::Ready { .. } => Phase::ReadySeen,
        Marker::Need { .. } => Phase::NeedSeen,
    });
    if let Some(noise) = scanner.noise_text().filter(|_| conn.verbose > 0) {
        note(&format!("skipped remote login output: {noise:?}"));
    }
    Ok((
        Link {
            child,
            to,
            from,
            pending: pending.into(),
            muxed: conn.transport.multiplexes(call),
        },
        marker,
    ))
}

// ---- session state that survives reconnects --------------------------------

/// What the client knows about its session across links (DESIGN §5.2).
pub struct State {
    pub host: String,
    /// Known once the first WELCOME arrives (not before, for `--new`).
    pub session: Option<String>,
    pub instance: Option<u64>,
    /// Offset of the next output byte we expect.
    pub offset: u64,
    pub unacked: Unacked,
    pub observer: ModeObserver,
    pub identity: String,
    /// Set once the terminal has seen session output (for resets).
    pub attached_once: bool,
    /// A reconnect status line / title is on the terminal (DESIGN §5.4).
    pub status_shown: bool,
    /// What the status line last wrote over the stream, and how many notes
    /// had been written by then: drawing the same again is skipped
    /// (acs-ysx).
    pub status_drawn: (Vec<u8>, u64),
    /// Ring the bell when command mode arms (DESIGN §6.1).
    pub command_bell: bool,
    /// A bell waits for the output to reach a boundary.
    pub bell_pending: bool,
    /// Send Ctrl-L after reconnecting to a session (DESIGN §5.2).
    pub redraw_on_reconnect: bool,
    /// Whether the input sent so far is inside a bracketed paste.
    pub paste: keys::PasteTracker,
    /// The command-key detector (DESIGN §6.1). It belongs to the local
    /// terminal, not to a link, so there is one of it for as long as the
    /// client runs: a press held when the link dies, when a backoff
    /// expires into a redial attempt, or when the session comes back is
    /// still the first half of the double tap on the other side. The
    /// escape window is the only thing that ends a half-finished gesture
    /// (acs-e80).
    pub detector: Detector,
    /// Take the session from whoever holds it on the **next** attach, and
    /// then stop (acs-y5r). Agreement to a takeover is about the person
    /// who was attached when it was given, so it is spent by the attach it
    /// was given for rather than riding along on every later redial.
    pub force_next: bool,
    /// The transport of the link now in hand, when that link is a channel
    /// on acs's shared ssh master (acs-9n3) — the redial after it may end
    /// that master ([`LinkEnd::failed_the_connection`]).
    ///
    /// The transport, not a flag: an alias is resolved again **before**
    /// every redial (DESIGN §7.3), so by the time the redial runs
    /// `ssh -O exit` the destination may already be another host — whose
    /// master is somebody else's live connection, and whose socket is not
    /// the one that just died.
    pub master: Option<ssh::Transport>,
    /// When the link now in hand was WELCOMEd, or `None` while it has not
    /// been (acs-omt2). The backoff resets after a link that *served* 30 s
    /// — measured from here — so a dial that spent its whole timeout
    /// waiting on a silent host never counts as a connection that lasted.
    pub welcomed_at: Option<std::time::Instant>,
    /// A command on pipes, not a terminal (DESIGN §5.5).
    pub pipe: Option<crate::exec::Pipe>,
    /// The window-title prefix in force (acs-1ncw, DESIGN §5.4), if any.
    pub title_prefix: Option<TitlePrefix>,
    /// That prefix rendered for this session, as [`write_frame`] puts it
    /// in front of every title the program sets; empty for none.
    pub title_bytes: Vec<u8>,
}

impl State {
    /// Render the title prefix again, after what its placeholders stand
    /// for changed: the session became known, or a redial chose another
    /// host.
    pub fn retitle(&mut self) {
        self.title_bytes = self
            .title_prefix
            .as_ref()
            .map(|p| p.render(self.session.as_deref()))
            .unwrap_or_default();
    }
}

/// Why a link ended, so far as this side can tell (acs-n1m). It decides
/// one thing: whether the connection the link ran on is still worth
/// anything, and so whether the redial ends the master that link was a
/// channel on (DESIGN §7.1).
///
/// Only what the serve loop actually observed is in here. The far end
/// saying *why* it is finished — the session ended, somebody took it over,
/// the host refused us — is not a lost link at all: those are
/// [`Outcome::Exit`], and an `acs` that leaves on one never touches the
/// master, so a sibling on it keeps its connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEnd {
    /// The transport is gone: EOF on its pipes, a write to it that failed,
    /// or the poll watching them failing. ssh exits when its connection
    /// does — that is what `ServerAliveInterval=0` (DESIGN §3) leaves it
    /// to the TCP stack to notice — so this is the connection having
    /// failed until something says otherwise — which, for EOF on a
    /// channel, ssh's exit status may ([`LinkEnd::Exited`]).
    Transport,
    /// Nothing came back in time: `ACS_DEAD_MS` of silence, or
    /// `ACS_NETCHECK_MS` after this machine's network moved (acs-ft1), or
    /// a handshake that was accepted and then went quiet. The transport is
    /// still running and the host is not answering.
    Silent,
    /// Bytes arrived on the link and ended it — a frame this client could
    /// not decode. The connection carried those bytes a moment ago, so it
    /// is up; what broke is the conversation on this one channel.
    Channel,
    /// EOF on a channel whose ssh then exited with the remote command's
    /// status — anything but 255 ([`Link::eof`], acs-b4f): the command
    /// ended, and the connection under it said so.
    Exited,
    /// This machine's network moved under a link still owed its `WELCOME`
    /// (acs-xo1): abandoned, and dialled again at once by
    /// [`connect_and_serve`], which is the only thing that sees this.
    Moved,
}

impl LinkEnd {
    /// Whether the evidence says the **connection** failed rather than
    /// only this channel on it — and so whether the redial should take the
    /// master the lost link ran on down with it (DESIGN §7.1, acs-n1m).
    ///
    /// [`LinkEnd::Silent`] is on the blunt side on purpose: from here a
    /// master whose TCP died without noticing looks exactly like a network
    /// that stopped answering, and of the two mistakes, keeping a wedged
    /// master is the one that strands somebody.
    pub fn failed_the_connection(self) -> bool {
        match self {
            LinkEnd::Transport | LinkEnd::Silent | LinkEnd::Moved => true,
            LinkEnd::Channel | LinkEnd::Exited => false,
        }
    }
}

/// How serving a link ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Leave with this exit code.
    Exit(u8),
    /// The link died, and how; the session may still be there.
    LinkLost(LinkEnd),
}

fn proxy_args(args: &ClientArgs, state: &State, resuming: bool) -> Vec<String> {
    match (&state.session, &args.target) {
        (Some(name), _) => {
            let mode = if resuming {
                Mode::Attach
            } else {
                Mode::AttachOrCreate
            };
            vec![
                "_proxy".into(),
                "--session".into(),
                name.clone(),
                "--mode".into(),
                crate::proxy::mode_arg(mode).into(),
            ]
        }
        (None, Target::New) => vec!["_proxy".into(), "--new".into()],
        (None, Target::Named(name) | Target::Pick(name)) => vec![
            "_proxy".into(),
            "--session".into(),
            name.clone(),
            "--mode".into(),
            "attach-or-create".into(),
        ],
    }
}

fn hello(args: &ClientArgs, state: &State, force: bool) -> Hello {
    let mode = match (&state.session, &args.target) {
        (Some(_), _) if state.instance.is_some() => Mode::Attach,
        (None, Target::New) => Mode::Create,
        _ => Mode::AttachOrCreate,
    };
    let session = state
        .session
        .clone()
        .or_else(|| match &args.target {
            Target::Named(n) | Target::Pick(n) => Some(n.clone()),
            Target::New => None,
        })
        .unwrap_or_default();
    let mut h = fresh_hello(args, session, mode, state.identity.clone(), force);
    h.resume = state.instance.map(|instance| Resume {
        instance,
        offset: state.offset,
    });
    h.pipe = state.pipe.is_some();
    h
}

/// A HELLO that resumes nothing, for `session` in `mode`: the terminal as
/// it is now, and the command line's command.
fn fresh_hello(
    args: &ClientArgs,
    session: String,
    mode: Mode,
    identity: String,
    force: bool,
) -> Hello {
    Hello {
        proto: proto::PROTO_VERSION,
        session,
        mode,
        identity,
        force,
        term: std::env::var("TERM").unwrap_or_default(),
        colorterm: std::env::var("COLORTERM").unwrap_or_default(),
        size: sys::get_winsize(STDIN).unwrap_or_default(),
        resume: None,
        command: args.command.clone(),
        pipe: false,
    }
}

/// The HELLO a plain `acs <host>` sends ahead on its menu's connection
/// (acs-xvg): the one the first connection would send for `default` —
/// what `run` builds from a fresh state — which `_proxy --pick --eager`
/// attaches at once when nothing is detached.
pub fn pick_hello(args: &ClientArgs, default: &str) -> Hello {
    fresh_hello(
        args,
        default.to_string(),
        Mode::AttachOrCreate,
        identity(),
        args.force,
    )
}

// ---- running ---------------------------------------------------------------

/// Run the session until it ends or the user leaves; returns the exit code.
/// `picked` is the first connection when the session menu opened it;
/// `timing`, the first connection's clock; `netwatch`, the client's network
/// watcher (DESIGN §5.3).
pub fn run(
    args: ClientArgs,
    picked: Option<Picked>,
    timing: Timing,
    netwatch: Option<crate::netwatch::NetWatch>,
) -> u8 {
    let pipe = crate::exec::without_terminal(&args, sys::isatty(STDIN), sys::isatty(STDOUT));
    if !pipe && !sys::isatty(STDIN) {
        eprintln!("acs: stdin is not a terminal");
        return code::USAGE;
    }
    if let Err(e) = tty::install_emergency_restore() {
        eprintln!("acs: {e}");
        return code::ERROR;
    }
    // On pipes the signals that end acs end the command first (§5.5).
    let ends = [libc::SIGWINCH, libc::SIGINT, libc::SIGTERM, libc::SIGHUP];
    let signals = match sys::signals::install(&ends[..if pipe { 4 } else { 1 }]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("acs: {e}");
            return code::ERROR;
        }
    };
    let _ = sys::signals::ignore(libc::SIGPIPE);
    let mut state = State {
        host: args.conn.host_name().to_string(),
        session: match &args.target {
            Target::Named(n) | Target::Pick(n) => Some(n.clone()),
            Target::New => None,
        },
        instance: None,
        offset: 0,
        unacked: Unacked::new(0),
        observer: ModeObserver::new(),
        identity: identity(),
        attached_once: false,
        status_shown: false,
        status_drawn: (Vec::new(), 0),
        command_bell: command_bell(&args.conn.config),
        bell_pending: false,
        redraw_on_reconnect: redraw_on_reconnect(&args) && !pipe,
        paste: keys::PasteTracker::default(),
        detector: Detector::new(escape_config()),
        force_next: args.force,
        master: picked
            .as_ref()
            .filter(|p| p.link.muxed)
            .map(|_| args.conn.transport.clone()),
        welcomed_at: None,
        pipe: pipe.then(|| crate::exec::Pipe::new(args.null_stdin)),
        // On pipes there is no window to title, only the command's bytes.
        title_prefix: (!pipe)
            .then(|| TitlePrefix::for_connection(&args.conn))
            .flatten(),
        title_bytes: Vec::new(),
    };
    state.retitle();
    let mut raw: Option<RawMode> = None;
    let result = crate::reconnect::run(
        &args,
        &mut state,
        &mut raw,
        &signals,
        picked,
        timing,
        netwatch.as_ref(),
    );
    leave(&mut state, &mut raw);
    result
}

/// Put the local terminal back the way we found it.
///
/// A sequence the program left unfinished is **ended** here and not handed
/// back (acs-p4u, unlike [`write_over_stream`]): acs is going, nothing more
/// of that stream will ever arrive, and a terminal left inside a CSI would
/// eat the first bytes of whatever runs next — the shell's own prompt.
pub fn leave(state: &mut State, raw: &mut Option<RawMode>) {
    crate::reconnect::clear_status(state);
    debug_assert!(notes::agrees(&state.observer), "notes lost the stream");
    let out = state.observer.leave_sequence();
    if !out.is_empty() {
        let _ = sys::write_all(STDOUT, &out);
    }
    state.observer.clear();
    notes::stream(&state.observer);
    *raw = None;
}

/// Write bytes of acs's own — the status line (DESIGN §5.4) — over a stream
/// that carries on afterwards (acs-p4u).
///
/// They cannot wait for a boundary the way a bell or an `acs:` note does
/// (§7): the status line explains a terminal that has just stopped
/// responding, and the boundary it would wait for may never come. So the
/// program's unfinished sequence is ended before them and re-opened after,
/// leaving the stream where acs found it — for the CSI or the character
/// that can be re-opened, which is the common case; where it cannot be
/// ([`ModeObserver::reopen_sequence`]), ending it is still better than
/// writing into it.
pub fn write_over_stream(state: &State, bytes: &[u8]) {
    let _ = sys::write_all(STDOUT, &over_stream(state, bytes));
}

/// What [`write_over_stream`] writes.
pub(crate) fn over_stream(state: &State, bytes: &[u8]) -> Vec<u8> {
    // The notes ride on the same knowledge of the stream (acs-ysx): a
    // mismatch here is an observer that moved without telling them.
    debug_assert!(notes::agrees(&state.observer), "notes lost the stream");
    let mut out = state.observer.interrupt_sequence().to_vec();
    out.extend_from_slice(bytes);
    out.extend_from_slice(&state.observer.reopen_sequence().unwrap_or_default());
    out
}

/// How many `acs:` notes have been written: one may have scrolled the
/// status line off its row (acs-ysx).
pub(crate) fn notes_written() -> u64 {
    notes::count()
}

/// Connect once: dial, handshake, and serve until the link ends.
/// `resuming` is true for a redial after a lost link, and `ended` is how
/// the link before this one ended — `None` before there was one (acs-n1m).
/// `picked`, a connection the session menu opened, is used instead of
/// dialing. `timing` is this connection's clock. `netwatch` is the client's
/// network watcher, polled here too so a change is noticed while the link
/// is up and not only while it is down (acs-ft1).
///
/// A handshake this machine's network moved under is made again at once
/// (acs-xo1, DESIGN §5.3): the dial does that itself while it waits for the
/// marker, and a link past its marker but not yet WELCOMEd ends in
/// [`LinkEnd::Moved`], which is answered here and never returned.
#[allow(clippy::too_many_arguments)]
pub fn connect_and_serve(
    args: &ClientArgs,
    state: &mut State,
    raw: &mut Option<RawMode>,
    signals: &OwnedFd,
    resuming: bool,
    ended: Option<LinkEnd>,
    mut picked: Option<Picked>,
    timing: &mut Timing,
    netwatch: Option<&crate::netwatch::NetWatch>,
) -> Outcome {
    loop {
        let first = picked.take();
        match connect_once(
            args, state, raw, signals, resuming, ended, first, timing, netwatch,
        ) {
            Outcome::LinkLost(LinkEnd::Moved) => {
                // A master is a connection made from the network that went.
                if let Some(old) = state.master.take() {
                    crate::mux::stop(&old);
                }
                timing.mark(Phase::NetworkMoved);
                if args.conn.verbose > 0 {
                    note("the network moved under the handshake — dialing again");
                }
            }
            o => return o,
        }
    }
}

/// One go of [`connect_and_serve`].
#[allow(clippy::too_many_arguments)]
fn connect_once(
    args: &ClientArgs,
    state: &mut State,
    raw: &mut Option<RawMode>,
    signals: &OwnedFd,
    resuming: bool,
    ended: Option<LinkEnd>,
    picked: Option<Picked>,
    timing: &mut Timing,
    netwatch: Option<&crate::netwatch::NetWatch>,
) -> Outcome {
    let timeout = match resuming {
        true => redial_timeout(),
        false => answer_timeout(false),
    };
    // Built before the dial so it can go out with it (acs-trw); the size
    // it carries is the terminal's as of now, and `serve` follows a
    // SIGWINCH that lands while the handshake is in flight.
    let greeting = hello(args, state, state.force_next);
    let size = greeting.size;
    let greeting = Msg::Hello(greeting).to_bytes();
    if let Some(p) = picked {
        let mut link = p.link;
        let size = match p.greeted {
            // The HELLO that went ahead with the dial has been attached
            // already, nothing being detached (acs-xvg): its WELCOME is on
            // the way, and only what of it the pipe would not take is
            // still to write.
            Some(sent) => sent,
            // The menu's connection is past its marker and owes the HELLO
            // of the session the user picked (DESIGN §4.4).
            None => {
                link.pending = greeting;
                size
            }
        };
        state.master = link.muxed.then(|| args.conn.transport.clone());
        return serve(
            args, state, raw, signals, link, p.rest, timeout, timing, size, netwatch,
        );
    }
    // The link that just died was a channel on acs's master. Whether the
    // master goes with it depends on what ended the link (acs-n1m): a
    // transport that is gone, or a host that stopped answering, is the
    // master's own connection having failed, and leaving it up would
    // answer the next client with a dead path (acs-9n3). A channel that
    // broke while the connection kept carrying bytes is not — ending the
    // master there drops every *other* acs session on it, each losing what
    // its user had typed (DESIGN §5.2), for a connection that was fine.
    //
    // The transport the link *ran on*, which is not `args.conn.transport` any
    // more if the alias resolved to another host a moment ago: that host's
    // master is a live connection of somebody else's.
    if let Some(old) = state.master.take().filter(|_| resuming) {
        // No reason means no evidence, and this is the direction to be
        // wrong in: a sibling redials, a stranded user waits.
        if ended.map_or(true, LinkEnd::failed_the_connection) {
            if args.conn.verbose > 0 {
                note(&format!(
                    "ending the shared ssh master the lost link ran on ({})",
                    old.destination
                ));
            }
            crate::mux::stop(&old);
        } else if args.conn.verbose > 0 {
            note(&format!(
                "keeping the shared ssh master ({}): the channel ended, not the connection",
                old.destination
            ));
        }
    }
    // A redial never multiplexes (DESIGN §3): its whole job is to get a
    // connection of its own after one was lost.
    let call = match resuming {
        true => Call::Redial,
        false => Call::Session,
    };
    let pargs = proxy_args(args, state, resuming);
    let pargs: Vec<&str> = pargs.iter().map(String::as_str).collect();
    let (remote, sync) = remote_command(&args.conn, &pargs);
    // The proxy an install execs needs a HELLO of its own: the one that
    // went ahead with the dial was read past by the prelude.
    let again = sync.as_ref().map(|_| greeting.clone()).unwrap_or_default();
    // A redial honours the command keys while ssh has not asked for the
    // terminal (DialKeys) — where acs has a terminal to give it: raw mode,
    // and the foreground of the terminal it reads.
    let foreground = sys::tcgetpgrp(STDIN).is_ok_and(|p| p == sys::getpgrp());
    let dialed = match raw.as_mut().filter(|_| resuming && foreground) {
        Some(r) => {
            let mut keys = DialKeys {
                state,
                raw: r,
                handed: false,
                left: None,
            };
            let dialed = dial_watching(
                &args.conn,
                call,
                &remote,
                timeout,
                timing,
                greeting,
                netwatch,
                Some(&mut keys),
            );
            keys.finish();
            match keys.left {
                Some(Left::Detach) => return detached(state, raw),
                Some(Left::Interrupt) => {
                    // The fatal-signal path puts the terminal back and takes
                    // the status line down (tty::install_emergency_restore).
                    let _ = sys::kill(std::process::id() as i32, libc::SIGINT);
                    return Outcome::Exit(130);
                }
                None => dialed,
            }
        }
        None => {
            // Cooked mode while ssh may prompt (password, key touch).
            if let Some(r) = raw.as_mut() {
                let _ = r.suspend();
            }
            dial_watching(
                &args.conn, call, &remote, timeout, timing, greeting, netwatch, None,
            )
        }
    };
    let (link, marker) = match dialed {
        Ok(x) => x,
        Err(e) => {
            // A knock that cannot work as configured is final, on a redial
            // too (KNOCK_DESIGN §8).
            match knock_refusal(&e) {
                Some(crate::knock::Refusal::Config(m)) => {
                    note(m);
                    return Outcome::Exit(code::ERROR);
                }
                Some(r) if resuming && args.conn.verbose > 0 => note(&r.to_string()),
                _ => {}
            }
            // The dial itself did not come up: nothing reached the host,
            // so this is the connection, not a channel on one.
            if resuming {
                return Outcome::LinkLost(LinkEnd::Transport);
            }
            note(&e.to_string());
            // Persisting, the first connection's failure is waited out
            // like a later one's (DESIGN §5.3).
            return match persist(args) {
                true => Outcome::LinkLost(LinkEnd::Transport),
                false => Outcome::Exit(code::UNREACHABLE),
            };
        }
    };
    // The install, and then the session, on this same connection (acs-6k2,
    // DESIGN §8.1).
    let (link, rest) = match ready_or_install(&args.conn, link, marker, sync, &again, timing) {
        Ok(x) => x,
        Err((e, c)) => {
            note(&e);
            return Outcome::Exit(c);
        }
    };
    state.master = link.muxed.then(|| args.conn.transport.clone());
    serve(
        args, state, raw, signals, link, rest, timeout, timing, size, netwatch,
    )
}

/// The command that runs acs with `args` on the remote (DESIGN §8), and
/// the sync token its prelude waits for an install on, where acs may be
/// installed there: after `ACS-NEED` the prelude reads the install from
/// this same connection (acs-6k2), keyed by a token of this dial's so that
/// nothing else on its stdin can start one.
pub(crate) fn remote_command(conn: &Connection, args: &[&str]) -> (String, Option<String>) {
    let sync = conn.config.install_on_remote.value.then(sys::random_token);
    let remote = match &sync {
        Some(s) => ssh::remote_acs_installing(crate::VERSION, args, s),
        None => ssh::remote_acs(crate::VERSION, args),
    };
    (remote, sync)
}

/// A dial's `marker` taken to frames: on `ACS-NEED`, acs installed on the
/// same connection (DESIGN §8.1) — or refused, where `sync` is `None`
/// because `install_on_remote` is off — and `again` sent to the remote end
/// the install execs, since the prelude read past the one that went ahead
/// with the dial. The link and the bytes read after `ACS-READY`, or what
/// to say and the exit code, the link closed. Shared by the session and the
/// copy (ACSCP_DESIGN §10.3 item 7).
pub(crate) fn ready_or_install(
    conn: &Connection,
    mut link: Link,
    marker: Marker,
    sync: Option<String>,
    again: &[u8],
    timing: &mut Timing,
) -> Result<(Link, Vec<u8>), (String, u8)> {
    let fail = |link: Link, e: String, c: u8| {
        link.close();
        Err((e, c))
    };
    let dest = &conn.transport.destination;
    let (p, rest) = match marker {
        Marker::Ready { proto: p, rest } => (p, rest),
        Marker::Need { os, arch } => {
            // No token: install_on_remote is off, and the prelude has gone.
            let Some(sync) = sync else {
                let e = crate::install::not_installing(conn, &os, &arch);
                return fail(link, e, code::INSTALL_FAILED);
            };
            let to = link.to.as_raw_fd();
            if let Err(e) = crate::install::install(conn, &os, &arch, &sync, to, again) {
                return fail(link, e, code::INSTALL_FAILED);
            }
            match await_installed(&mut link) {
                Ok(x) => {
                    timing.mark(Phase::Installed);
                    note(&format!("installed acs {} on {dest}", crate::VERSION));
                    x
                }
                Err(e) => {
                    let e = crate::install::failed(dest, e);
                    return fail(link, e, code::INSTALL_FAILED);
                }
            }
        }
    };
    if p != proto::PROTO_VERSION {
        let e = format!(
            "remote acs speaks protocol {p}, this client {}",
            proto::PROTO_VERSION
        );
        return fail(link, e, code::ERROR);
    }
    Ok((link, rest))
}

/// After an install was sent over `link`: wait for the proxy the prelude
/// execs to say `ACS-READY`, and return its protocol and what came after.
/// `Err` is the remote's exit status when the connection ended first —
/// a failed step or a refusal, which the remote has already explained on
/// stderr.
///
/// No deadline, as the install's own calls never had one: the upload is
/// as slow as the link, and the connection's end is what says it failed.
fn await_installed(link: &mut Link) -> Result<(u16, Vec<u8>), Option<i32>> {
    let mut scanner = MarkerScanner::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::read(link.from.as_raw_fd(), &mut buf).unwrap_or(0);
        if n == 0 {
            return Err(link.child.wait().ok().and_then(|s| s.code()));
        }
        match scanner.push(&buf[..n]) {
            Some(Marker::Ready { proto, rest }) => return Ok((proto, rest)),
            // The prelude says ACS-NEED once; a second is not an answer.
            Some(Marker::Need { .. }) => return Err(None),
            None => {}
        }
    }
}

/// Leave detached: the terminal put back, and the way to reattach told.
fn detached(state: &mut State, raw: &mut Option<RawMode>) -> Outcome {
    leave(state, raw);
    note_detached(state);
    Outcome::Exit(code::DETACHED)
}

/// Tell the user the session was left detached, and how to reattach.
pub(crate) fn note_detached(state: &State) {
    let name = state.session.as_deref().unwrap_or_default();
    note(&format!(
        "detached from {}/{name} — {}",
        state.host,
        reattach_hint(&state.host, name)
    ));
}

/// How to get back to the session `name` on `host`, for the notes that end
/// a client while the session keeps running.
pub(crate) fn reattach_hint(host: &str, name: &str) -> String {
    format!("reattach with: acs {host} {name}")
}

/// After feeding or ticking the command detector: ring the bell when
/// command mode has just armed, and drop a bell still waiting once it is
/// over (DESIGN §6.1).
pub fn follow_detector(state: &mut State, was_armed: bool) {
    if !state.detector.armed() {
        state.bell_pending = false;
    } else if !was_armed && state.command_bell {
        // Only between sequences: a BEL inside the program's OSC would end
        // it early. Otherwise it goes with the output that gets there.
        if state.observer.at_boundary() {
            let _ = sys::write_all(STDOUT, b"\x07");
        } else {
            state.bell_pending = true;
        }
    }
}

/// Write session output to the terminal, with a waiting bell — and a note
/// waiting for the same thing (acs-z22) — at the first boundary in it.
fn write_output(state: &mut State, bytes: &[u8]) -> io::Result<()> {
    let r = write_frame(state, bytes);
    // Where the frame left the stream is where the next note may go, until
    // a frame moves it on.
    notes::stream(&state.observer);
    r
}

fn write_frame(state: &mut State, bytes: &[u8]) -> io::Result<()> {
    write_frame_to(state, bytes, &mut |b| sys::write_all(STDOUT, b))
}

/// [`write_frame`] through `write`, which tests stand in for the terminal.
fn write_frame_to(
    state: &mut State,
    bytes: &[u8],
    write: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let mut boundary = state.bell_pending || notes::waiting();
    let titles = !state.title_bytes.is_empty();
    if !boundary && !titles {
        write(bytes)?;
        state.observer.observe(bytes);
        return Ok(());
    }
    let mut out = Vec::with_capacity(bytes.len() + 1);
    let mut rest = bytes;
    loop {
        let (n, stop) = state.observer.observe_until(rest, boundary, titles);
        out.extend_from_slice(&rest[..n]);
        rest = &rest[n..];
        match stop {
            // Nowhere further in this frame may acs put anything of its
            // own: it is all one unfinished sequence, and what is waiting
            // waits for the next.
            None => break,
            // A title opens: the prefix goes in front of it (acs-1ncw).
            Some(Stop::Title) => out.extend_from_slice(&state.title_bytes),
            Some(Stop::Boundary) => {
                boundary = false;
                // Up to the boundary, with the bell spliced in as one write.
                if state.bell_pending {
                    state.bell_pending = false;
                    out.push(0x07);
                }
                if !out.is_empty() {
                    write(&out)?;
                    out.clear();
                }
                // The held notes go here, between the two halves of the
                // frame: on fd 2 rather than fd 1, so they cannot be part
                // of that one write, but the terminal sees them in the
                // order they are written. The rest of the frame follows
                // and may open a sequence of its own; that is the next
                // note's problem, not this one's.
                notes::stream(&state.observer);
            }
        }
    }
    if out.is_empty() {
        return Ok(());
    }
    write(&out)
}

/// Send INPUT for bytes for the program: what the user typed, or the
/// Ctrl-L after a reconnect.
fn queue_input(state: &mut State, out: &mut Vec<u8>, bytes: &[u8]) {
    // Bytes whose end cannot be numbered are not sent (acs-zxep); the
    // WELCOME check keeps that from happening with a real master.
    let Some(seq) = state.unacked.push(bytes) else {
        return;
    };
    state.paste.feed(bytes);
    proto::encode_input(seq, bytes, out);
}

/// Serve one link: finish the handshake, then relay until something ends
/// it. The HELLO is the link's `pending`: written with the dial already
/// (acs-trw), or still owed by a connection the session menu opened —
/// where it is still owed, the clock is told `HELLO sent` as the last of
/// it goes (acs-ftn). `sent_size` is the terminal size that HELLO carried.
#[allow(clippy::too_many_arguments)]
fn serve(
    args: &ClientArgs,
    state: &mut State,
    raw: &mut Option<RawMode>,
    signals: &OwnedFd,
    mut link: Link,
    early: Vec<u8>,
    handshake: Duration,
    timing: &mut Timing,
    mut sent_size: proto::WinSize,
    netwatch: Option<&crate::netwatch::NetWatch>,
) -> Outcome {
    // The host has until then to WELCOME us (acs-znr): liveness only starts
    // with the WELCOME.
    let mut handshake_until = sys::now_ms() + handshake.as_millis() as u64;
    let to = link.to.as_raw_fd();
    let from = link.from.as_raw_fd();
    let _ = sys::set_nonblocking(to, true);
    let _ = sys::set_nonblocking(from, true);
    let mut dec = Decoder::new();
    dec.push(&early);
    let mut out = OutQueue::from(std::mem::take(&mut link.pending));
    // How much of `out` is still the greeting (acs-ftn). Nothing in the
    // common case, where the dial wrote it whole and has said so; the tail
    // the dial's pipe would not take; or all of it on the menu's
    // connection when a session was picked from the menu, which owes that
    // session's HELLO after the list (DESIGN §4.4). It
    // sits at the front of `out` and is written before anything else, so
    // it is out once this many bytes have gone, and that is where the
    // clock is told.
    let mut owed = out.len();
    let mut buf = vec![0u8; 64 * 1024];
    // The detector is `state`'s: it carries over from the last link and from
    // the offline wait in between (DESIGN §6.1). The bell does not — one
    // waiting from an earlier link's command mode is moot.
    state.bell_pending = false;
    let mut welcomed = false;
    let mut exiting = false;
    let mut liveness = crate::reconnect::Liveness::new();
    // From here until this call returns, a note raised while the program
    // is halfway through a sequence waits for the frame that finishes it
    // (acs-z22). Dropped on every way out, which writes what is still
    // held: the notes that *end* a link — a protocol error, an ERROR
    // frame, the takeover — are raised in here too.
    let _notes = notes::Relaying::open();

    // Every way out of here that is not an exit code says *why*, because
    // the redial ends the shared master on some of them and not on others
    // (acs-n1m, DESIGN §7.1).
    let lost = |link: Link, why: LinkEnd| {
        link.close();
        Outcome::LinkLost(why)
    };

    loop {
        // Decode everything available first.
        loop {
            // Session output, the hottest path there is: written to the
            // terminal from the decoder's buffer, not copied out of it
            // into a `Msg` first (acs-atxu). Before the WELCOME a DATA
            // frame is no output of ours; the generic path ignores it.
            if welcomed {
                if let Some((offset, bytes)) = dec.next_data() {
                    liveness.heard();
                    // A frame whose end does not fit in a u64 is not one
                    // the master could have sent: undecodable, like any
                    // other (acs-shj7).
                    let Some((skip, end)) = data_span(state.offset, offset, bytes.len()) else {
                        note("protocol error: DATA frame past the end of the stream");
                        return lost(link, LinkEnd::Channel);
                    };
                    // Skip anything we already wrote (never expected).
                    if skip < bytes.len() {
                        timing.first_output();
                        // Time blocked on a terminal that is not reading is
                        // not the host's to answer for (acs-spd).
                        let began = sys::now_ms();
                        let wrote = match &mut state.pipe {
                            Some(p) => p.write(&bytes[skip..], sys::write_all),
                            None => write_output(state, &bytes[skip..]),
                        };
                        liveness.wrote_for(sys::now_ms().saturating_sub(began));
                        if wrote.is_err() {
                            // Nowhere for its output: end the command, as
                            // a closed ssh channel would (DESIGN §5.5).
                            if state.pipe.is_some() {
                                kill(&mut out);
                                hang_up(&mut out, link);
                            } else {
                                link.close();
                            }
                            return Outcome::Exit(code::ERROR);
                        }
                        state.offset = end;
                    }
                    continue;
                }
            }
            let msg = match dec.next_msg() {
                Ok(Some(m)) => m,
                Ok(None) => break,
                Err(e) => {
                    // Bytes got here and could not be read as a frame. The
                    // connection carried them, so it is up; this channel's
                    // conversation is what is over.
                    note(&format!("protocol error: {e}"));
                    return lost(link, LinkEnd::Channel);
                }
            };
            liveness.heard();
            match msg {
                Msg::Welcome(w) if !welcomed => {
                    // An input position with no room above it is not a
                    // master's: rebasing onto it would leave our input
                    // nothing to be numbered with (acs-zxep).
                    if !crate::resume::welcome_input_seq_fits(w.input_seq) {
                        note("the session's input sequence is out of range");
                        link.close();
                        return Outcome::Exit(code::ERROR);
                    }
                    welcomed = true;
                    state.welcomed_at = Some(std::time::Instant::now());
                    timing.mark(Phase::WelcomeReceived);
                    let first = state.instance.is_none();
                    let same = state.instance == Some(w.instance);
                    if !first && !same {
                        note("the session was restarted");
                    }
                    // A one-shot command's session is the command's, as
                    // quiet as `ssh host command` (DESIGN §7.7).
                    if w.created && (!args.one_shot || args.conn.verbose > 0) {
                        note(&format!("new session '{}' on {}", w.session, state.host));
                    }
                    // On pipes only a lossless resume carries on: there is
                    // no screen to repaint what a gap lost (DESIGN §5.5).
                    if state.pipe.is_some() && !w.created && w.kind != AttachKind::Resumed {
                        note("the command's output was lost");
                        link.close();
                        return Outcome::Exit(code::ERROR);
                    }
                    state.session = Some(w.session.clone());
                    state.retitle();
                    state.instance = Some(w.instance);
                    state.unacked.rebase(w.input_seq, same);
                    if !same {
                        // Another program's input: no paste of ours is open.
                        state.paste = keys::PasteTracker::default();
                    }
                    if raw.is_none() && state.pipe.is_none() {
                        match RawMode::enter(STDIN) {
                            Ok(r) => *raw = Some(r),
                            Err(e) => {
                                note(&format!("cannot use the terminal: {e}"));
                                link.close();
                                return Outcome::Exit(code::ERROR);
                            }
                        }
                    } else if let Some(r) = raw.as_mut() {
                        // Keys typed during the redial were for a link that
                        // was down: dropped, as while waiting (DESIGN §5.2).
                        let _ = r.resume_discarding();
                    }
                    match w.kind {
                        // The same program, whose modes ssh's prompt took
                        // away (acs-9t7p): back on, since it set them once;
                        // then the sequence its stream was in when the
                        // prompt stepped out of it, which the next byte
                        // carries on (acs-2m14).
                        AttachKind::Resumed => {
                            let on = state.observer.prompt_restore();
                            if !on.is_empty() {
                                write_over_stream(state, &on);
                            }
                            let back = state.observer.resume_sequence();
                            if !back.is_empty() {
                                let _ = sys::write_all(STDOUT, &back);
                            }
                            notes::stream(&state.observer);
                        }
                        // Neither of these two streams carries on where it
                        // stopped, so a sequence left unfinished is ended
                        // and not re-opened (acs-p4u): another program is
                        // talking now, or the same one across a gap whose
                        // next byte may start anywhere. The status line put
                        // the terminal back inside it, so the end of it is
                        // written here even when nothing else is.
                        AttachKind::Fresh => {
                            // Another program: undo the modes the last one
                            // left on before forgetting them, or leave()
                            // could not (acs-xk4).
                            let mut out = state.observer.leave_sequence();
                            if !w.created {
                                // dtach's attach: clear, the program redraws.
                                out.extend_from_slice(b"\x1b[H\x1b[J");
                            }
                            if !out.is_empty() {
                                let _ = sys::write_all(STDOUT, &out);
                            }
                            state.observer.clear();
                            notes::stream(&state.observer);
                        }
                        AttachKind::Gap => {
                            // The same program, still in its modes: keep
                            // them for leave(), but not a half-seen sequence.
                            let mut out = state.observer.interrupt_sequence().to_vec();
                            out.extend_from_slice(b"\x1b[H\x1b[J");
                            out.extend_from_slice(&state.observer.prompt_restore());
                            let _ = sys::write_all(STDOUT, &out);
                            state.observer.resync();
                            notes::stream(&state.observer);
                        }
                    }
                    state.offset = w.offset;
                    state.attached_once = true;
                    // Spent (acs-y5r). The agreement was about whoever was
                    // attached a moment ago; hours later a redial may find
                    // somebody else there, and that is a new question.
                    state.force_next = false;
                    // Resend what the master may not have (DESIGN §5.2).
                    if !state.unacked.is_empty() {
                        let (seq, bytes) = state.unacked.pending();
                        proto::encode_input(seq, &bytes, out.tail());
                    }
                    // Then the end of input, and the kill, where either was
                    // asked for: the master takes each once (DESIGN §5.5).
                    if let Some(p) = &state.pipe {
                        if p.eof {
                            end_input(state.unacked.next_seq(), out.tail());
                        }
                        if p.kill {
                            kill(&mut out);
                            exiting = true;
                        }
                    }
                    // Then Ctrl-L, so the program repaints (DESIGN §5.2):
                    // after what was typed before the drop, before anything
                    // typed now, and as input, so a later resume resends it
                    // like any key and the master writes it once. Not for a
                    // program just started, which has nothing to repaint,
                    // nor into a paste the program has not seen the end of.
                    if !w.created && state.redraw_on_reconnect && !state.paste.open() {
                        queue_input(state, out.tail(), &[CTRL_L]);
                    }
                    // The size went out with the HELLO, which now leaves
                    // before ssh has even connected (acs-trw): a window
                    // resized while the handshake was in flight raised a
                    // SIGWINCH that no RESIZE followed, since only a
                    // welcomed link sends them. Catch it up here, so the
                    // program starts on the size the terminal has.
                    if let Ok(s) = sys::get_winsize(STDIN) {
                        if s != sent_size {
                            sent_size = s;
                            Msg::Resize(s).encode(out.tail());
                        }
                    }
                    crate::reconnect::on_welcome(state, w.kind, out.tail());
                }
                Msg::Busy { identity, since } if !welcomed => {
                    match crate::reconnect::ask_takeover(state, &identity, since) {
                        true => {
                            // The question took the user's time, not the host's.
                            handshake_until = sys::now_ms() + handshake.as_millis() as u64;
                            state.force_next = true;
                            let again = hello(args, state, true);
                            sent_size = again.size;
                            Msg::Hello(again).encode(out.tail())
                        }
                        false => {
                            link.close();
                            return Outcome::Exit(code::TAKEN_OVER);
                        }
                    }
                }
                Msg::Error { code: c, message } => {
                    note(&message);
                    link.close();
                    let exit = match c {
                        proto::err::NO_SESSION => {
                            // A command on pipes ended while this client was
                            // away: ended from the menu, or left unclaimed
                            // past its bound (DESIGN §5.5, acs-f1sp).
                            if state.instance.is_some() {
                                note(match state.pipe {
                                    Some(_) => "the command's session has ended: its exit status and any output not written here are lost",
                                    None => "the session has ended",
                                });
                            }
                            code::NO_SESSION
                        }
                        _ => code::ERROR,
                    };
                    return Outcome::Exit(exit);
                }
                Msg::Ack { seq } => state.unacked.ack(seq),
                // The answer to a question a network change asked, and the
                // only thing that is (acs-br2): bytes the host wrote before
                // the network moved are not evidence the link survived it.
                Msg::Pong(n) => liveness.pong(n),
                // The master checks on us too (DESIGN §5.3, acs-ode).
                Msg::Ping(n) => Msg::Pong(n).encode(out.tail()),
                Msg::Exit { status } => {
                    // On pipes the master waits to hear the EXIT arrived.
                    if state.pipe.is_some() {
                        Msg::Detach.encode(out.tail());
                        hang_up(&mut out, link);
                    } else {
                        link.close();
                    }
                    return Outcome::Exit(sys::exit_code(status));
                }
                Msg::Takeover => {
                    link.close();
                    let name = state.session.clone().unwrap_or_default();
                    leave(state, raw);
                    note(&format!(
                        "another client took over {}/{name} — {}",
                        state.host,
                        reattach_hint(&state.host, &name)
                    ));
                    return Outcome::Exit(code::TAKEN_OVER);
                }
                other => {
                    if args.conn.verbose > 0 {
                        note(&format!("ignoring {}", other.kind()));
                    }
                }
            }
        }

        // On pipes the master keeps output until it is written out here.
        if let Some(p) = &mut state.pipe {
            if p.acked != state.offset {
                p.acked = state.offset;
                Msg::Ack { seq: p.acked }.encode(out.tail());
            }
        }
        let before = out.len();
        if !out.flush(to) {
            return lost(link, LinkEnd::Transport);
        }
        if owed > 0 {
            owed -= (before - out.len()).min(owed);
            if owed == 0 {
                timing.hello(true);
            }
        }

        let now = sys::now_ms();
        // A note waiting for the program to finish its sequence is not
        // waiting for ever: a program that stopped mid-sequence, or a link
        // that died there, must not swallow it (acs-z22).
        notes::flush_due(now);
        let mut soonest: Option<u64> = None;
        // `None` orders below every `Some`, hence the `or`: the soonest
        // deadline seen, or `d` when it is the first.
        let mut consider = |d: u64| soonest = soonest.min(Some(d)).or(Some(d));
        if let Some(d) = state.detector.deadline() {
            consider(d);
        }
        if let Some(d) = notes::deadline() {
            consider(d);
        }
        if welcomed {
            consider(liveness.next_deadline_ms());
        } else {
            consider(handshake_until);
        }

        let mut fds = [
            sys::pollfd(from, libc::POLLIN),
            sys::pollfd(signals.as_raw_fd(), libc::POLLIN),
            // Not polled at all when not wanted: a pipe's writer gone is a
            // POLLHUP for ever, which would read the end again and again.
            sys::wait_for(
                STDIN,
                // On pipes, not past its end, nor faster than the host takes it.
                if welcomed
                    && !exiting
                    && state.pipe.as_ref().map_or(true, |p| {
                        !p.eof && state.unacked.len() < PIPE_UNACKED && out.len() < PIPE_UNACKED
                    })
                {
                    libc::POLLIN
                } else {
                    0
                },
            ),
            sys::pollfd(to, if out.is_empty() { 0 } else { libc::POLLOUT }),
            sys::pollfd(netwatch.map(|w| w.fd()).unwrap_or(-1), libc::POLLIN),
        ];
        if sys::poll(&mut fds, sys::poll_timeout_ms(soonest, now)).is_err() {
            return lost(link, LinkEnd::Transport);
        }

        if fds[1].revents != 0 {
            for sig in sys::signals::drain(signals.as_raw_fd()) {
                if sig == libc::SIGWINCH && welcomed {
                    if let Ok(s) = sys::get_winsize(STDIN) {
                        Msg::Resize(s).encode(out.tail());
                    }
                } else if let Some(p) = state.pipe.as_mut().filter(|_| sig != libc::SIGWINCH) {
                    // Kept, so a redial that the same signal's ssh forced
                    // still delivers it (DESIGN §5.5).
                    p.kill = true;
                    if welcomed {
                        kill(&mut out);
                    }
                    exiting = true;
                }
            }
        }

        // This machine's network moved under a link that is still up
        // (acs-ft1). The drain is unconditional — the descriptor has to be
        // emptied or the poll it woke would never sleep again — and a hint
        // that changed no network is not a change at all (acs-6p8).
        //
        // What it buys is a question, not a redial: the host is pinged now
        // and has `ACS_NETCHECK_MS` to answer, so a link that survived the
        // change costs nothing and one that did not is replaced in about a
        // second rather than after ten of silence.
        //
        // Before the WELCOME there is nothing to ask — liveness starts with
        // it — and a change that took a network away has probably taken
        // the handshake's connection with it, so the link is abandoned and
        // dialled again at once (acs-xo1, as the dial does before its
        // marker). ssh is past its prompts here. A change that only added
        // a network is read and dropped rather than accepted (acs-0n8): the
        // networks held stay where they were, and the kernel's next word
        // about the same move is the same change again, instead of "not a
        // change" against a set that has already moved.
        if fds[4].revents != 0 {
            if let Some(change) = netwatch.and_then(|w| w.changed()) {
                if welcomed {
                    liveness.netcheck(out.tail());
                    change.acted();
                } else if change.removed() {
                    change.acted();
                    return lost(link, LinkEnd::Moved);
                }
            }
        }

        // Keys: through the command detector.
        let mut action = None;
        if fds[2].revents != 0 {
            match sys::read(STDIN, &mut buf) {
                // On pipes, stdin's bytes as they are, and its end passed on.
                r if state.pipe.is_some() => match r.unwrap_or(0) {
                    0 => {
                        if let Some(p) = &mut state.pipe {
                            p.eof = true;
                        }
                        end_input(state.unacked.next_seq(), out.tail());
                    }
                    n => queue_input(state, out.tail(), &buf[..n]),
                },
                Ok(0) | Err(_) => {
                    // The terminal went away: leave the session running.
                    Msg::Detach.encode(out.tail());
                    out.flush(to);
                    link.close();
                    return Outcome::Exit(code::DETACHED);
                }
                Ok(n) => {
                    let was = state.detector.armed();
                    let o = state.detector.feed(&buf[..n], sys::now_ms());
                    follow_detector(state, was);
                    queue_input(state, out.tail(), &o.forward);
                    action = o.action;
                }
            }
        } else if state
            .detector
            .deadline()
            .is_some_and(|d| sys::now_ms() >= d)
        {
            let was = state.detector.armed();
            let o = state.detector.tick(sys::now_ms());
            follow_detector(state, was);
            // A press whose window ran out before the WELCOME was typed
            // into the dial: dropped, as offline() drops it (acs-wnhd,
            // DESIGN §6.1). Stdin is not read until then, so this is the
            // only way a key reaches here early.
            if welcomed {
                queue_input(state, out.tail(), &o.forward);
            }
        }
        match action {
            Some(Action::Detach) => {
                Msg::Detach.encode(out.tail());
                flush_briefly(&mut out, to);
                link.close();
                return detached(state, raw);
            }
            Some(Action::Exit) => {
                kill(&mut out);
                exiting = true;
            }
            None => {}
        }

        if fds[0].revents != 0 {
            match sys::read(from, &mut buf) {
                Ok(0) => {
                    let why = link.eof();
                    return lost(link, why);
                }
                Ok(n) => {
                    dec.push(&buf[..n]);
                    // Bytes from the host are proof it is there. Their
                    // frames are decoded at the top of the next iteration,
                    // after the tick below, so without this a terminal that
                    // stopped reading for longer than the dead interval —
                    // write_output blocks meanwhile — would look like a lost
                    // link, with PONGs sitting in the pipe (acs-7k7).
                    liveness.heard();
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return lost(link, LinkEnd::Transport),
            }
        }

        if welcomed {
            match liveness.tick(out.tail()) {
                crate::reconnect::Health::Ok => {}
                crate::reconnect::Health::Dead => return lost(link, LinkEnd::Silent),
            }
        } else if sys::now_ms() >= handshake_until {
            // Accepted, then silent: a redial goes back to its backoff, and
            // so does a first connection when persisting; otherwise the
            // reconnect loop gives up on it, as for any other first-link
            // failure (acs-ddck).
            if state.instance.is_none() {
                note(&format!(
                    "no answer from {} within {} s",
                    args.conn.transport.destination,
                    handshake.as_secs_f32()
                ));
            }
            return lost(link, LinkEnd::Silent);
        }
    }
}

/// How much input a command on pipes may have in flight, unacknowledged
/// or not yet written to the link, before stdin waits (DESIGN §5.5).
const PIPE_UNACKED: usize = 1 << 20;

/// The empty INPUT that ends a command's stdin after `seq` bytes (§5.5).
fn end_input(seq: u64, out: &mut Vec<u8>) {
    Msg::Input { seq, bytes: vec![] }.encode(out);
}

/// Ask the master to end the session. This connection is the attached
/// one, so the master lets the kill through on that ground; the identity
/// goes along to name who asked (acs-fbo).
fn kill(out: &mut OutQueue) {
    Msg::Kill {
        identity: identity(),
        force: true,
    }
    .encode(out.tail());
}

/// Write what is queued for the link, for at most half a second: the last
/// word before the link is closed.
fn flush_briefly(out: &mut OutQueue, to: RawFd) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !out.is_empty() && Instant::now() < deadline {
        if !out.flush(to) {
            break;
        }
        let mut p = [sys::pollfd(to, libc::POLLOUT)];
        let _ = sys::poll(&mut p, 50);
    }
}

/// The last word on a link: written, then the host given a second to hang
/// up, which says it was read — closing the link kills ssh, and with it
/// whatever ssh had not sent yet.
fn hang_up(out: &mut OutQueue, link: Link) {
    flush_briefly(out, link.to.as_raw_fd());
    let from = link.from.as_raw_fd();
    let until = sys::now_ms() + 1000;
    let mut buf = [0u8; 4096];
    while sys::now_ms() < until {
        let mut p = [sys::pollfd(from, libc::POLLIN)];
        let _ = sys::poll(&mut p, 50);
        match sys::read(from, &mut buf) {
            Ok(0) => break,
            Err(e) if e.kind() != io::ErrorKind::WouldBlock => break,
            _ => {}
        }
    }
    link.close();
}

/// Where a DATA frame at `offset` with `len` bytes stands against the
/// `have` bytes already written: how many of its leading bytes to skip
/// (all of them, or more, for a frame already written) and the stream
/// offset its end reaches.
///
/// `None` for a frame whose end does not fit in a `u64` (acs-shj7, the
/// client's side of acs-hpf): the offset comes off the wire, and
/// `offset + len` used to be an unguarded addition that aborted a debug
/// build and wrapped in a release one.
fn data_span(have: u64, offset: u64, len: usize) -> Option<(usize, u64)> {
    let end = offset.checked_add(len as u64)?;
    let skip = usize::try_from(have.saturating_sub(offset)).unwrap_or(usize::MAX);
    Some((skip, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// acs-shj7: a DATA frame whose end overflows a u64 is refused rather
    /// than added up — the unguarded sum panicked a debug build.
    #[test]
    fn a_data_frame_past_the_end_of_the_stream_is_refused() {
        assert_eq!(data_span(0, u64::MAX, 1), None);
        assert_eq!(data_span(10, u64::MAX - 2, 8), None);
        // The end exactly at u64::MAX still fits.
        assert_eq!(data_span(0, u64::MAX - 4, 4), Some((0, u64::MAX)));
        // Ordinary frames: fresh, partly written, already written.
        assert_eq!(data_span(10, 10, 5), Some((0, 15)));
        assert_eq!(data_span(12, 10, 5), Some((2, 15)));
        assert_eq!(data_span(20, 10, 5), Some((10, 15)));
    }

    /// Regression (acs-u904): a redial's deadline was counted from the
    /// spawn even after ssh took the terminal for a prompt, so a password
    /// typed in more than 30 s was killed under the user. From the hand-off
    /// the prompt gets its own window; it is still a deadline, so a hung
    /// prompt ends the dial, and one that leaves longer stays as it was.
    #[test]
    fn a_prompt_gets_its_own_window_from_the_hand_off() {
        let t0 = Instant::now();
        let s = Duration::from_secs;
        // Not handed: the dial's own timeout from the spawn.
        assert_eq!(dial_deadline(t0, s(30), None, s(120)), t0 + s(30));
        // Handed at 25 s: two minutes from there, not 5 s.
        assert_eq!(
            dial_deadline(t0, s(30), Some(t0 + s(25)), s(120)),
            t0 + s(145)
        );
        // Still bounded: nothing hands out more than the prompt's window.
        assert!(dial_deadline(t0, s(30), Some(t0 + s(25)), s(120)) < t0 + s(146));
        // A prompt never shortens a longer timeout already running.
        assert_eq!(
            dial_deadline(t0, s(300), Some(t0 + s(1)), s(120)),
            t0 + s(300)
        );
    }

    /// acs-n1m: which endings take the shared ssh master down with them.
    /// A channel that broke while the connection was demonstrably carrying
    /// bytes does not — ending the master there drops every other acs
    /// session on it for nothing. Everything else does, including silence:
    /// a wedged master and a wedged network are the same evidence from
    /// here, and a stranded user is worse than a dropped sibling.
    #[test]
    fn only_an_ending_that_blames_the_connection_ends_the_master() {
        assert!(LinkEnd::Transport.failed_the_connection());
        assert!(LinkEnd::Silent.failed_the_connection());
        assert!(!LinkEnd::Channel.failed_the_connection());
        assert!(!LinkEnd::Exited.failed_the_connection());
        // No reason at all is the blunt side too: `connect_and_serve` ends
        // the master when it is given `None`.
        let unknown: Option<LinkEnd> = None;
        assert!(unknown.map_or(true, LinkEnd::failed_the_connection));
    }

    /// acs-b4f: EOF on a channel is read from ssh's exit status. 255 is
    /// ssh's own failure, the connection; anything else is the remote
    /// command's. An ssh still running at the bound, and any link that is
    /// not a channel on the master, keep the old answer — and the latter
    /// without waiting at all.
    #[test]
    fn eof_on_a_channel_is_read_from_how_ssh_exited() {
        let link = |sh: &str, muxed: bool| {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", sh])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let to: OwnedFd = child.stdin.take().unwrap().into();
            let from: OwnedFd = child.stdout.take().unwrap().into();
            Link {
                child,
                to,
                from,
                pending: Vec::new(),
                muxed,
            }
        };
        // acs-cgvc: the reading is not raced against the clock. A shell
        // that exits gets a bound no loaded machine reaches (the wait ends
        // at the exit, not the bound); only the ssh still running is given
        // a short one, and only a lower bound is asserted on it.
        let eof = |sh: &str, muxed: bool, bound: Duration| {
            let mut l = link(sh, muxed);
            let t = Instant::now();
            let why = l.eof_within(bound);
            l.close();
            (why, t.elapsed())
        };
        let ample = Duration::from_secs(60);
        assert_eq!(eof("exit 1", true, ample).0, LinkEnd::Exited);
        assert_eq!(eof("exit 6", true, ample).0, LinkEnd::Exited);
        assert_eq!(eof("exit 255", true, ample).0, LinkEnd::Transport);
        assert_eq!(eof("kill -9 $$", true, ample).0, LinkEnd::Transport);
        let (why, took) = eof("exec sleep 30", true, REAP_BOUND);
        assert_eq!(why, LinkEnd::Transport);
        assert!(took >= REAP_BOUND, "gave up before the bound: {took:?}");
        let (why, took) = eof("exec sleep 30", false, ample);
        assert_eq!(why, LinkEnd::Transport);
        assert!(took < ample, "a link off the master waited: {took:?}");
    }

    /// acs-odd: the configured `local_forwards` join the command line's
    /// `-L` rather than replacing it; an alias's own list beats the global
    /// one; `none` on either side says no forward at all; and a spec given
    /// on both sides is bound once.
    #[test]
    fn the_configured_forwards_merge_with_the_command_lines() {
        let dir = crate::testutil::TempDir::new();
        let file = dir.path().join("config.yaml");
        std::fs::write(
            &file,
            "local_forwards: [8080:localhost:80]\n\
             aliases:\n  \
               db:\n    local_forwards: 5432:db.internal:5432\n    hosts: [{host: a}]\n  \
               quiet:\n    local_forwards: none\n    hosts: [{host: b}]\n",
        )
        .unwrap();
        let config = crate::config::Config::load_files(&[file]).unwrap();
        let forwards = |argv: &[&str]| {
            let parsed = cli::parse(argv.iter().map(OsString::from), None).unwrap();
            let Parsed::Run(mut a) = parsed else {
                panic!("{argv:?}")
            };
            a.conn.config = config.clone();
            apply_local_forwards(&mut a);
            a.conn.transport.local_forwards.clone()
        };
        // A plain host, and an alias with no list of its own, take the
        // global one.
        assert_eq!(forwards(&["box"]), ["8080:localhost:80"]);
        // The alias's own list replaces it, `user@` and all.
        assert_eq!(forwards(&["db"]), ["5432:db.internal:5432"]);
        assert_eq!(forwards(&["me@db"]), ["5432:db.internal:5432"]);
        // `none` on the alias: nothing is forwarded.
        assert!(forwards(&["quiet"]).is_empty());
        // The command line's own -L is kept, and the configured one added
        // after it — repeated -L adds up, for ssh and here.
        assert_eq!(
            forwards(&["-L", "9000:localhost:9000", "db"]),
            ["9000:localhost:9000", "5432:db.internal:5432"]
        );
        // The same spec on both sides binds the port once; ssh would bind
        // the first and warn about the second.
        assert_eq!(
            forwards(&["-L", "8080:localhost:80", "box"]),
            ["8080:localhost:80"]
        );
        // `-L none` drops what is configured, and only that.
        assert!(forwards(&["-L", "none", "box"]).is_empty());
        assert!(forwards(&["-L", "none", "db"]).is_empty());
        assert_eq!(
            forwards(&["-L", "none", "-L", "9000:localhost:9000", "db"]),
            ["9000:localhost:9000"]
        );
    }

    /// acs-z22: a note goes where the bell goes — at a boundary of the
    /// program's stream — and only while a frame loop is relaying one.
    ///
    /// The delay is the whole risk of this: a note about a dial that is
    /// still hanging is worth nothing once the dial has finished. So the
    /// gate holds a note in exactly one case, and this says which.
    #[test]
    fn a_note_waits_for_a_boundary_only_while_a_frame_loop_is_relaying() {
        notes::capture();
        // Outside the frame loop — the dial, the offline wait, alias
        // resolution — there is no frame in flight and nothing waits.
        note("dialling");
        assert_eq!(notes::written(), ["acs: dialling\r\n"]);

        let relaying = notes::Relaying::open();
        // Inside it, but between frames (and before the first one), the
        // stream is at a boundary: still nothing waits.
        note("between frames");
        assert_eq!(notes::written(), ["acs: between frames\r\n"]);

        // A frame that ended halfway through an escape sequence.
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[1;3");
        notes::stream(&o);
        note("first");
        note("second");
        assert!(notes::written().is_empty(), "written into the sequence");
        // The frame that finishes it releases both, oldest first.
        o.observe(b"1m");
        notes::stream(&o);
        assert_eq!(notes::written(), ["acs: first\r\n", "acs: second\r\n"]);

        // And nothing is held behind them afterwards.
        note("after");
        assert_eq!(notes::written(), ["acs: after\r\n"]);
        drop(relaying);
        note("outside again");
        assert_eq!(notes::written(), ["acs: outside again\r\n"]);
    }

    /// acs-z22: what is held is delayed, never dropped. A program that
    /// stops mid-sequence, or a link that dies there, must not swallow a
    /// note — which is what makes the wait bounded rather than open-ended.
    #[test]
    fn a_held_note_survives_a_program_that_stops_mid_sequence() {
        notes::capture();
        let relaying = notes::Relaying::open();
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[1;3");
        notes::stream(&o);
        note("held");
        // Nothing is due while the bytes that would finish the sequence
        // may still be on their way.
        let raised = sys::now_ms();
        notes::flush_due(raised);
        assert!(notes::written().is_empty());
        assert!(notes::deadline().is_some_and(|d| d > raised));
        // The sequence never finishes: `ACS_NOTE_HOLD_MS` later the note
        // is written rather than lost — over the sequence, not into it
        // (acs-ysx).
        notes::flush_due(raised + 60_000);
        assert_eq!(notes::written(), ["\x1b\\acs: held\r\n\x1b[1;3"]);
        assert_eq!(notes::deadline(), None);

        // The way out of the frame loop writes what is still held, so the
        // notes that end a link — a protocol error, an ERROR frame, the
        // takeover — arrive even when the last frame left a sequence open.
        note("on the way out");
        assert!(notes::written().is_empty());
        drop(relaying);
        assert_eq!(notes::written(), ["\x1b\\acs: on the way out\r\n\x1b[1;3"]);
        notes::stream(&ModeObserver::new());
    }

    /// acs-ysx: a note raised outside the frame loop — the dial, the
    /// offline wait, alias resolution, an exit note — knows nothing of the
    /// terminal, and the terminal may be inside the program's CSI: the
    /// last frame left it there, and the status line put it back. Such a
    /// note is written over the sequence, as the status line is, and not
    /// into it.
    #[test]
    fn a_note_outside_the_frame_loop_steps_over_an_open_sequence() {
        notes::capture();
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[1;31");
        notes::stream(&o);
        note("mid-outage");
        assert_eq!(notes::written(), ["\x1b\\acs: mid-outage\r\n\x1b[1;31"]);
        // A string cannot be handed back: it is ended and stays ended.
        o.observe(b"\x1b]2;half a tit");
        notes::stream(&o);
        note("in a title");
        assert_eq!(notes::written(), ["\x1b\\acs: in a title\r\n"]);
        // At a boundary the note goes out as it is.
        notes::stream(&ModeObserver::new());
        note("plain");
        assert_eq!(notes::written(), ["acs: plain\r\n"]);
    }

    /// acs-1ncw: with a title prefix, every title the program sets is
    /// written with the prefix in front, frames split anywhere, the bell
    /// still at the first boundary; the title put back after an outage has
    /// it too, in front of the program's title as the program wrote it.
    #[test]
    fn a_title_prefix_goes_in_front_of_every_title() {
        let mut conn = Connection::new(crate::ssh::Transport::new("a"), 0);
        conn.alias = Some("lab".into());
        conn.config.title_prefix.value = "{alias}/{session}: ".into();
        let mut state = test_state();
        state.title_prefix = crate::title::TitlePrefix::for_connection(&conn);
        state.session = Some("main".into());
        state.retitle();
        assert_eq!(state.title_bytes, b"lab/main: ");
        let stream = b"$ \x1b]2;vim x\x07\x1b]1;icon\x07";
        let want = b"$ \x1b]2;lab/main: vim x\x07\x1b]1;icon\x07";
        for split in 0..=stream.len() {
            let mut out = Vec::new();
            state.observer = ModeObserver::new();
            for frame in [&stream[..split], &stream[split..]] {
                write_frame_to(&mut state, frame, &mut |b| {
                    out.extend_from_slice(b);
                    Ok(())
                })
                .unwrap();
            }
            assert_eq!(out, want, "split at {split}");
        }
        assert_eq!(state.observer.title(), Some(&b"vim x"[..]));
        assert_eq!(
            crate::reconnect::restored_title(&state),
            b"\x1b]2;lab/main: vim x\x07"
        );
        // The bell waits for the title to end, and the prefix is still put
        // in front of the next.
        state.observer = ModeObserver::new();
        state.observer.observe(b"\x1b]0;");
        state.bell_pending = true;
        let mut out = Vec::new();
        write_frame_to(&mut state, b"t\x07\x1b]0;u\x07", &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, b"t\x07\x07\x1b]0;lab/main: u\x07");
        assert!(!state.bell_pending);
        // With no title set, the neutral one has the prefix too.
        state.observer = ModeObserver::new();
        assert_eq!(
            crate::reconnect::restored_title(&state),
            b"\x1b]2;lab/main: acs: devbox\x07"
        );
        // With none, frames pass as they are.
        state.title_prefix = None;
        state.retitle();
        let mut out = Vec::new();
        write_frame_to(&mut state, stream, &mut |b| {
            out.extend_from_slice(b);
            Ok(())
        })
        .unwrap();
        assert_eq!(out, stream);
    }

    /// Regression (acs-esyy): while a redial has handed ssh the terminal,
    /// a note — a `-v` network trace, a dial phase — is held rather than
    /// written into ssh's prompt, and taking the terminal back writes every
    /// one of them, in order, with nothing left behind.
    #[test]
    fn a_note_waits_while_ssh_has_the_terminal() {
        notes::capture();
        note("before");
        assert_eq!(notes::written(), ["acs: before\r\n"]);
        notes::hand_over();
        note("network: 120 bytes from the kernel");
        note("timing: ready");
        assert!(notes::written().is_empty(), "written into the prompt");
        notes::take_back();
        assert_eq!(
            notes::written(),
            [
                "acs: network: 120 bytes from the kernel\r\n",
                "acs: timing: ready\r\n"
            ]
        );
        note("after");
        assert_eq!(notes::written(), ["acs: after\r\n"]);
        // Taking back a terminal that was never handed over writes nothing.
        notes::take_back();
        assert!(notes::written().is_empty());
    }

    /// acs-ysx: the knowledge above is only as good as the calls that keep
    /// it, so the writes that step over the stream check it against the
    /// observer. An observer that moved without telling the notes is
    /// caught there, before a note is written blind.
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "notes lost the stream")]
    fn an_observer_that_moves_behind_the_notes_back_is_caught() {
        let mut state = test_state();
        state.observer.observe(b"\x1b[1;31");
        let _ = over_stream(&state, b"status");
    }

    fn test_state() -> State {
        State {
            host: "devbox".into(),
            session: None,
            instance: None,
            offset: 0,
            unacked: Unacked::new(0),
            observer: ModeObserver::new(),
            identity: String::new(),
            attached_once: false,
            status_shown: false,
            status_drawn: (Vec::new(), 0),
            command_bell: false,
            bell_pending: false,
            redraw_on_reconnect: false,
            paste: keys::PasteTracker::default(),
            detector: Detector::new(escape_config()),
            force_next: false,
            master: None,
            welcomed_at: None,
            pipe: None,
            title_prefix: None,
            title_bytes: Vec::new(),
        }
    }

    #[test]
    fn the_environment_decides_a_switch_over_the_configuration() {
        assert!(env_switch(None, true));
        assert!(!env_switch(None, false));
        assert!(env_switch(Some(""), true), "empty is unset");
        assert!(!env_switch(Some("0"), true));
        assert!(env_switch(Some("1"), false));
    }

    /// KNOCK_DESIGN §3.1: which dials knock. Every one that opens a
    /// connection of its own; none that joins acs's master; none without
    /// a knock. A redial can never join (it does not multiplex), so it
    /// always knocks — and a batch call is given a master only where one
    /// answers, so it knocks exactly when it dials plainly.
    #[test]
    fn a_dial_knocks_when_it_opens_its_own_connection() {
        let mut tr = ssh::Transport::new("gated");
        tr.mux = Some(crate::mux::Mux {
            dir: "/tmp".into(),
            persist: 300,
        });
        assert!(!dial_knocks(&tr, false), "no knock configured");
        assert!(!dial_knocks(&tr, true), "no knock configured");
        tr.knock = Some(crate::knock::Knock::parse("7000,8000").unwrap());
        assert!(dial_knocks(&tr, false), "a connection of its own");
        assert!(!dial_knocks(&tr, true), "a join of acs's master");
        // `dial_sharing` only ever joins where `mux::joinable`, which asks
        // `multiplexes` first: a redial never does, so it always knocks.
        assert!(!tr.multiplexes(Call::Redial));
        for call in [Call::Session, Call::Side, Call::Batch] {
            assert!(
                tr.multiplexes(call),
                "{call:?} may join, and then does not knock"
            );
        }
    }

    /// acs-fode: the stderr watch behind the hint (KNOCK_DESIGN §7), now
    /// two bits of one atomic rather than a channel, still tells a failure
    /// to connect from any other last words, split across reads or not, and
    /// is not fooled by an ssh that said nothing.
    #[test]
    fn the_stderr_watch_sees_a_failure_to_connect() {
        let watch = |script: &str| {
            let mut child = std::process::Command::new("sh")
                .args(["-c", script])
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let w = StderrWatch::new(child.stderr.take().unwrap());
            child.wait().unwrap();
            w.connect_failed()
        };
        assert!(watch(
            "echo 'ssh: connect to host g port 22: Connection refused' >&2"
        ));
        assert!(watch(
            "printf 'ssh: connect to host g port 22: Connection ti' >&2; sleep 0.05; echo 'med out' >&2"
        ));
        assert!(!watch("echo 'me@g: Permission denied (publickey).' >&2"));
        assert!(!watch("true"));
    }

    /// A refused knock travels in the dial's error, so that a caller can
    /// tell a configuration that cannot work from a host that is down.
    #[test]
    fn a_knock_refusal_is_read_back_from_the_dial_error() {
        use crate::knock::Refusal;
        let e = io::Error::other(Refusal::Config("knock: no".into()));
        assert_eq!(
            knock_refusal(&e),
            Some(&Refusal::Config("knock: no".into()))
        );
        assert_eq!(e.to_string(), "knock: no");
        let e = io::Error::other(Refusal::Unreachable("knock: down".into()));
        assert!(matches!(knock_refusal(&e), Some(Refusal::Unreachable(_))));
        assert_eq!(knock_refusal(&io::Error::other("timeout")), None);
        assert_eq!(knock_refusal(&io::ErrorKind::TimedOut.into()), None);
    }

    /// KNOCK_DESIGN §6: `--knock` (or `ACS_KNOCK`) over the entry's knock,
    /// which the alias resolution already put over its alias's; `--knock
    /// none` drops it, and a configured `none` knocks nothing.
    #[test]
    fn the_command_lines_knock_wins_over_the_entrys() {
        use crate::config::{HostEntry, Origin, Setting};
        use crate::knock::Knock;
        let entry = |k: Option<Option<&str>>| HostEntry {
            host: "h".into(),
            user: None,
            reachability_check: true,
            prefer: false,
            identity_file: None,
            persist: None,
            local_networks: Vec::new(),
            knock: k.map(|k| Setting {
                value: k.map(|s| Knock::parse(s).unwrap()),
                origin: None,
            }),
            title_prefix: None,
            origin: Origin::default(),
            jump: None,
        };
        let k = |s: &str| Knock::parse(s).unwrap();
        let cli = Some(k("9,8"));
        assert_eq!(knock_for(None, &entry(Some(Some("1,2")))), Some(k("1,2")));
        assert_eq!(knock_for(None, &entry(Some(None))), None);
        assert_eq!(knock_for(None, &entry(None)), None);
        assert_eq!(knock_for(Some(&cli), &entry(Some(Some("1,2")))), cli);
        assert_eq!(knock_for(Some(&cli), &entry(None)), cli);
        assert_eq!(knock_for(Some(&None), &entry(Some(Some("1,2")))), None);
    }

    /// acs-txt: `persist` is the entry in use's, else the alias's, else the
    /// global setting; `--persist` beats them all. (ACS_PERSIST is
    /// `env_switch`, above: the process environment is not set here, since
    /// tests run in parallel.)
    #[test]
    fn persist_follows_entry_alias_global_and_the_flag_wins() {
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(
            &f,
            "\
persist: true
reachability_interval: 7s
aliases:
  off:
    persist: false
    reachability_interval: 300ms
    hosts:
      - host: a
        persist: true
      - host: b
  plain: [{host: c}]
",
        )
        .unwrap();
        let config = crate::config::Config::load_files(&[f]).unwrap();
        let args = |dest: &str, flag: bool, entry: Option<usize>| {
            let mut a = match cli::parse([dest].iter().map(OsString::from), None).unwrap() {
                Parsed::Run(a) => *a,
                other => panic!("{other:?}"),
            };
            a.conn.config = config.clone();
            a.persist = flag;
            a.conn.entry = entry;
            a
        };
        // The entry in use, then the alias, then the global setting.
        assert!(persist(&args("off", false, Some(0))));
        assert!(!persist(&args("off", false, Some(1))));
        assert!(!persist(&args("off", false, None)));
        assert!(persist(&args("plain", false, Some(0))));
        assert!(persist(&args("elsewhere", false, None)));
        // The flag over everything.
        assert!(persist(&args("off", true, Some(1))));
        // The interval: the alias's, else the global one.
        assert_eq!(
            reachability_interval(&args("off", false, None)),
            Duration::from_millis(300)
        );
        assert_eq!(
            reachability_interval(&args("me@plain", false, None)),
            Duration::from_secs(7)
        );
    }
}
