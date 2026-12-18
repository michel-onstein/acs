//! `acs list <host>` (DESIGN §4.3): ask the remote proxy for every
//! session's STATUS and print a table. `acs list` asks every alias in the
//! configuration at once (DESIGN §7.3).

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use crate::cli::ClientArgs;
use crate::client::{self, code};
use crate::proto::{Decoder, Marker, Msg, StatusInfo};
use crate::ssh::{self, Call};
use crate::sys;

/// How many sessions one host may report. A frame can be a megabyte, so an
/// unbounded list is a host filling the client's memory rather than
/// answering; no real host has anywhere near this many (acs-rip).
pub(crate) const MAX_SESSIONS: usize = 1024;

/// Add one reported session to a listing, refusing a host that reports
/// more than [`MAX_SESSIONS`] (acs-rip).
pub(crate) fn push_session(sessions: &mut Vec<StatusInfo>, s: StatusInfo) -> Result<(), Failure> {
    if sessions.len() >= MAX_SESSIONS {
        return Err(Failure::BadReply(format!(
            "more than {MAX_SESSIONS} sessions in one listing"
        )));
    }
    sessions.push(s);
    Ok(())
}

/// Why a host's sessions could not be listed.
#[derive(Debug)]
pub(crate) enum Failure {
    /// No connection, or no answer in time.
    Unreachable(String),
    /// The proxy answered with something that is not a STATUS reply, or
    /// with an ERROR saying why it could not list.
    BadReply(String),
    /// A knock that cannot work as configured (KNOCK_DESIGN §5, §8).
    Refused(String),
    /// acs could not be installed for the session menu (DESIGN §8.1): what
    /// to say, and the exit status, as the session's own dial gives them.
    Install(String, u8),
}

impl Failure {
    /// What to tell the user about `host`.
    pub(crate) fn message(&self, host: &str) -> String {
        match self {
            Failure::Unreachable(e) | Failure::Refused(e) | Failure::Install(e, _) => e.clone(),
            Failure::BadReply(e) => format!("bad reply from {host}: {e}"),
        }
    }

    /// The client's exit status for it.
    pub(crate) fn code(&self) -> u8 {
        match self {
            Failure::Unreachable(_) => code::UNREACHABLE,
            Failure::BadReply(_) | Failure::Refused(_) => code::ERROR,
            Failure::Install(_, c) => *c,
        }
    }

    /// A dial that did not come up: a knock refused as configured, or no
    /// connection.
    pub(crate) fn dial(e: io::Error) -> Failure {
        match client::knock_refusal(&e) {
            Some(crate::knock::Refusal::Config(m)) => Failure::Refused(m.clone()),
            _ => Failure::Unreachable(e.to_string()),
        }
    }
}

pub fn run(args: &ClientArgs) -> ExitCode {
    let host = args.conn.host_name();
    match query(args, Call::Side, client::answer_timeout(false)) {
        Ok(Some(sessions)) => crate::print_out(&render(host, &sessions, sys::unix_now())),
        Ok(None) => crate::print_out(&format!("{}\n", not_installed(host))),
        Err(f) => {
            eprintln!("acs: {}", f.message(host));
            return ExitCode::from(f.code());
        }
    }
    ExitCode::SUCCESS
}

/// `acs list`: every alias, each resolved as a connection would be
/// (DESIGN §7.3) and asked in parallel, so a slow or dead host holds up
/// only its own line. Exits 0 if every host answered, 255 if any did not.
pub fn run_all(args: &ClientArgs) -> ExitCode {
    let aliases: Vec<&str> = args
        .conn
        .config
        .hosts
        .iter()
        .map(|a| a.name.as_str())
        .collect();
    if aliases.is_empty() {
        eprintln!("acs: {}", no_aliases(&args.conn.config));
        return ExitCode::from(code::USAGE);
    }
    // Nobody can type a password into several ssh at once (Call::Batch), so
    // a host gets the redial's limit rather than the first connection's.
    let timeout = client::answer_timeout(true);
    let answers: Vec<_> = std::thread::scope(|s| {
        let asks: Vec<_> = aliases
            .iter()
            .map(|&alias| s.spawn(move || ask(args, alias, timeout)))
            .collect();
        asks.into_iter()
            .map(|t| t.join().expect("a list thread panicked"))
            .collect()
    });

    let mut listed = Vec::new();
    let mut quiet = String::new();
    let mut failed = Vec::new();
    for (alias, answer) in aliases.into_iter().zip(answers) {
        match answer {
            Ok(Some(sessions)) if sessions.is_empty() => {
                quiet.push_str(&format!("no sessions on {alias}\n"))
            }
            Ok(Some(sessions)) => listed.push((alias, sessions)),
            Ok(None) => quiet.push_str(&format!("{}\n", not_installed(alias))),
            Err(Failure::Unreachable(e) | Failure::Refused(e) | Failure::Install(e, _)) => {
                failed.push(format!("acs: {alias}: {e}"))
            }
            Err(Failure::BadReply(e)) => failed.push(format!("acs: bad reply from {alias}: {e}")),
        }
    }
    crate::print_out(&format!("{}{quiet}", render_all(&listed, sys::unix_now())));
    for f in &failed {
        eprintln!("{f}");
    }
    if failed.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(code::UNREACHABLE)
    }
}

/// Why `acs list` without a host has nothing to ask: no configuration file
/// at all (naming where it looked), or one that defines no alias.
pub(crate) fn no_aliases(config: &crate::config::Config) -> String {
    let what = if config.files.is_empty() {
        format!(
            "no configuration (looked for {} and {})",
            crate::config_cmd::pretty(&crate::config::global_path()),
            crate::config_cmd::pretty(&crate::config::local_path())
        )
    } else {
        "no host aliases in the configuration".to_string()
    };
    format!("{what}: list one host with acs list <host>, or add an alias with acs config host add <alias> <host>")
}

/// Resolve `alias` and ask the host it stands for now, in BatchMode — on
/// the master acs already has up for that host, if it has one (acs-hmv):
/// a host with a session open answers without another handshake.
pub(crate) fn ask(
    base: &ClientArgs,
    alias: &str,
    timeout: Duration,
) -> Result<Option<Vec<StatusInfo>>, Failure> {
    let mut args = base.clone();
    client::resolve_alias(&mut args.conn, alias).map_err(Failure::Unreachable)?;
    // After the alias is resolved: the socket is named for the host it
    // stands for now, as the session's was.
    crate::mux::join(&mut args.conn.transport);
    query(&args, Call::Batch, timeout)
}

pub(crate) fn not_installed(host: &str) -> String {
    format!(
        "no sessions on {host} (acs {} is not installed there)",
        crate::VERSION
    )
}

/// Ask the host's proxy (`_proxy --list`) for every session's STATUS, all
/// within `timeout`; `Ok(None)` if acs of our version is not installed
/// there.
pub(crate) fn query(
    args: &ClientArgs,
    call: Call,
    timeout: Duration,
) -> Result<Option<Vec<StatusInfo>>, Failure> {
    let deadline = Instant::now() + timeout;
    let remote = ssh::remote_acs(crate::VERSION, &["_proxy", "--list"]);
    // Nothing to send ahead: `_proxy --list` speaks first and this call
    // never sends a HELLO.
    let (link, marker) = client::dial(
        &args.conn,
        call,
        &remote,
        timeout,
        &mut crate::timing::Timing::off(),
        Vec::new(),
    )
    .map_err(Failure::dial)?;
    let rest = match marker {
        Marker::Ready { rest, .. } => rest,
        Marker::Need { .. } => {
            link.close();
            return Ok(None);
        }
    };
    let mut dec = Decoder::new();
    dec.push(&rest);
    let late = format!(
        "no answer from {} within {} s",
        args.conn.transport.destination,
        timeout.as_secs_f32()
    );
    let listed = read_listing(
        &mut dec,
        link.from_fd().as_raw_fd(),
        deadline,
        Until::Eof,
        &late,
        &mut sys::wait_readable,
    );
    link.close();
    listed.map(|l| Some(l.sessions))
}

/// Where a listing ends: the one way the two connections that carry one
/// differ (acs-bsar).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Until {
    /// The connection closing: `_proxy --list`, which ends after its list.
    /// An ERROR is the answer at once — the host could not list (acs-mum0)
    /// — frames of no listing's are passed over, and a failed read is
    /// taken for the close.
    Eof,
    /// LIST_END: `_proxy --pick`, whose connection stays open. An ERROR
    /// ahead of the list is kept with it (a session that would not end);
    /// one and then the close is the failure to report (acs-5jrq). Any
    /// other frame is a bad reply, and closing before the end a failure.
    End,
}

/// One list from the proxy: every session's STATUS, and the message of an
/// ERROR sent along (only with [`Until::End`]).
pub(crate) struct Listing {
    pub(crate) sessions: Vec<StatusInfo>,
    pub(crate) error: Option<String>,
}

/// Read one list of sessions from `from` (what `dec` holds already first)
/// up to `until`, by `deadline`: `wait` says whether `from` turned
/// readable in time, and `late` is what to report when it did not.
pub(crate) fn read_listing(
    dec: &mut Decoder,
    from: RawFd,
    deadline: Instant,
    until: Until,
    late: &str,
    wait: &mut dyn FnMut(RawFd, Instant) -> io::Result<bool>,
) -> Result<Listing, Failure> {
    let mut answer = Listing {
        sessions: Vec::new(),
        error: None,
    };
    let mut buf = [0u8; 16 * 1024];
    loop {
        match dec.next_msg() {
            // Bounded (acs-rip).
            Ok(Some(Msg::StatusReply(s))) => {
                push_session(&mut answer.sessions, s)?;
                continue;
            }
            Ok(Some(Msg::Error { message, .. })) if until == Until::Eof => {
                return Err(Failure::BadReply(message))
            }
            Ok(Some(Msg::Error { message, .. })) => {
                answer.error = Some(message);
                continue;
            }
            Ok(Some(Msg::ListEnd)) if until == Until::End => return Ok(answer),
            Ok(Some(_)) if until == Until::Eof => continue,
            Ok(Some(other)) => {
                return Err(Failure::BadReply(format!("unexpected {}", other.kind())))
            }
            Ok(None) => {}
            Err(e) => return Err(Failure::BadReply(e.to_string())),
        }
        // A host that goes quiet after its marker must not hold us forever.
        match wait(from, deadline) {
            Ok(true) => {}
            Ok(false) => return Err(Failure::Unreachable(late.to_string())),
            Err(e) => return Err(Failure::Unreachable(e.to_string())),
        }
        match sys::read(from, &mut buf) {
            Ok(n) if n > 0 => dec.push(&buf[..n]),
            Err(e) if until == Until::End => return Err(Failure::Unreachable(e.to_string())),
            // Closed.
            _ => {
                return match until {
                    Until::Eof => Ok(answer),
                    Until::End => Err(match answer.error {
                        Some(e) => Failure::BadReply(e),
                        None => Failure::Unreachable(
                            "the connection closed before the session list".into(),
                        ),
                    }),
                }
            }
        }
    }
}

/// Compact durations in one unit: `42s`, `7m`, `3h`, `12d`.
pub fn span(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

const HEAD: [&str; 6] = ["NAME", "STATE", "WHO", "IDLE", "AGE", "COMMAND"];

/// One session's cells, in the order of [`HEAD`].
fn cells(s: &StatusInfo, now: u64) -> Vec<String> {
    // Every field here was chosen by the remote host, and the table is
    // acs's own interface rather than the session's byte stream, so none of
    // it may steer the terminal (acs-w1z). The name is validated on the way
    // in (`proto`), the identity and the command have no grammar at all.
    let safe = crate::safe::display;
    vec![
        safe(&s.name),
        // A command on pipes is no terminal's to attach (§5.5), linked or
        // not: WHO's parentheses still say which.
        match (s.pipe, s.attached) {
            (true, _) => "piped",
            (_, true) => "attached",
            _ => "detached",
        }
        .to_string(),
        if s.identity.is_empty() {
            "-".to_string()
        } else if s.attached {
            safe(&s.identity)
        } else {
            format!("({})", safe(&s.identity))
        },
        span(s.idle_secs),
        span(now.saturating_sub(s.created_at)),
        safe(&s.command),
    ]
}

/// `rows` under `head`, each column as wide as its widest cell (the last,
/// the command, is not padded).
fn table(head: &[&str], rows: &[Vec<String>]) -> String {
    table_lines(head, rows).concat()
}

/// The lines of [`table`], each ending in `\n`: the heading, then a line
/// per row.
///
/// Columns are measured in terminal columns ([`crate::menu::width`]), not
/// characters: a wide character in a cell (an identity in CJK, an emoji)
/// would otherwise push every column after it out of line (acs-75de).
fn table_lines(head: &[&str], rows: &[Vec<String>]) -> Vec<String> {
    use crate::menu::width as cols;
    let mut width: Vec<usize> = head.iter().map(|h| cols(h)).collect();
    for r in rows {
        for (w, c) in width.iter_mut().zip(r.iter()) {
            *w = (*w).max(cols(c));
        }
    }
    let line = |cells: &[&str]| -> String {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            s.push_str(c);
            if i < cells.len() - 1 {
                let pad = width[i] - cols(c) + 2;
                s.extend(std::iter::repeat(' ').take(pad));
            }
        }
        s.trim_end().to_string() + "\n"
    };
    let mut out = vec![line(head)];
    for r in rows {
        out.push(line(&r.iter().map(String::as_str).collect::<Vec<_>>()));
    }
    out
}

/// The `acs list` table of `sessions` as lines without their `\n`: the
/// heading first (the session menu, DESIGN §4.4).
pub(crate) fn lines(sessions: &[StatusInfo], now: u64) -> Vec<String> {
    let rows: Vec<Vec<String>> = sessions.iter().map(|s| cells(s, now)).collect();
    unterminated(table_lines(&HEAD, &rows))
}

/// `lines` without their `\n`, for the menu.
fn unterminated(lines: Vec<String>) -> Vec<String> {
    lines
        .into_iter()
        .map(|mut l| {
            l.pop();
            l
        })
        .collect()
}

/// Every host's sessions as rows under a HOST column, and that heading:
/// what [`host_lines`] and [`render_all`] lay out.
fn host_table<S: AsRef<[StatusInfo]>>(
    hosts: &[(&str, S)],
    now: u64,
) -> ([&'static str; 7], Vec<Vec<String>>) {
    let rows = hosts
        .iter()
        .flat_map(|(host, sessions)| {
            sessions.as_ref().iter().map(move |s| {
                let mut row = vec![host.to_string()];
                row.extend(cells(s, now));
                row
            })
        })
        .collect();
    let mut head = ["HOST"; 7];
    head[1..].copy_from_slice(&HEAD);
    (head, rows)
}

/// The `acs list` table of every host's sessions under a HOST column, as
/// lines without their `\n`: the heading, then each host's sessions in
/// order (the session menu on every host, DESIGN §7.3).
pub(crate) fn host_lines(hosts: &[(&str, &[StatusInfo])], now: u64) -> Vec<String> {
    let (head, rows) = host_table(hosts, now);
    unterminated(table_lines(&head, &rows))
}

/// The table `acs list <host>` prints.
pub fn render(host: &str, sessions: &[StatusInfo], now: u64) -> String {
    if sessions.is_empty() {
        return format!("no sessions on {host}\n");
    }
    let rows: Vec<Vec<String>> = sessions.iter().map(|s| cells(s, now)).collect();
    table(&HEAD, &rows)
}

/// The table `acs list` prints: the sessions of every host that has any,
/// under a HOST column; empty if none has.
pub fn render_all(hosts: &[(&str, Vec<StatusInfo>)], now: u64) -> String {
    let (head, rows) = host_table(hosts, now);
    if rows.is_empty() {
        return String::new();
    }
    table(&head, &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// acs-rip: one frame is bounded at a megabyte, but the *number* of
    /// them was not, so a host could answer a listing forever and fill the
    /// client's memory. No real host has a thousand sessions.
    #[test]
    fn a_host_cannot_report_an_unbounded_number_of_sessions() {
        let mut sessions = Vec::new();
        for i in 0..MAX_SESSIONS {
            push_session(&mut sessions, StatusInfo::default())
                .unwrap_or_else(|_| panic!("refused an honest session at {i}"));
        }
        let e = push_session(&mut sessions, StatusInfo::default()).unwrap_err();
        assert!(
            matches!(&e, Failure::BadReply(m) if m.contains("more than")),
            "{e:?}"
        );
        assert_eq!(sessions.len(), MAX_SESSIONS, "the refused one was kept");
        // And it is reported as a bad reply, not as an unreachable host.
        assert_eq!(e.code(), code::ERROR);
    }

    /// `frames` as the proxy would send them, then the close, read as a
    /// listing up to `until` (acs-bsar).
    fn read_back(frames: &[Msg], until: Until) -> Result<Listing, Failure> {
        let (r, w) = sys::pipe().unwrap();
        let mut bytes = Vec::new();
        for f in frames {
            f.encode(&mut bytes);
        }
        sys::write_all(w.as_raw_fd(), &bytes).unwrap();
        drop(w);
        let deadline = Instant::now() + Duration::from_secs(5);
        read_listing(
            &mut Decoder::new(),
            r.as_raw_fd(),
            deadline,
            until,
            "late",
            &mut sys::wait_readable,
        )
    }

    fn error(message: &str) -> Msg {
        Msg::Error {
            code: 1,
            message: message.into(),
        }
    }

    /// One reader serves `--list` and `--pick` (acs-bsar); where they
    /// differ is where the list ends and what an ERROR in it means.
    #[test]
    fn one_reader_ends_a_listing_where_its_connection_does() {
        let one = || {
            Msg::StatusReply(StatusInfo {
                name: "main".into(),
                ..Default::default()
            })
        };
        // `--list`: the close ends it; LIST_END is passed over.
        let l = read_back(&[one(), Msg::ListEnd, one()], Until::Eof).unwrap();
        assert_eq!(l.sessions.len(), 2);
        // `--pick`: LIST_END ends it, and what follows is left unread.
        let l = read_back(&[one(), Msg::ListEnd, one()], Until::End).unwrap();
        assert_eq!(l.sessions.len(), 1);
        // ...and a close before it is a failure, not an empty host.
        let e = read_back(&[one()], Until::End).err().unwrap();
        assert!(matches!(e, Failure::Unreachable(_)), "{e:?}");
        // Anything else is a bad reply to `--pick`, passed over by `--list`.
        let e = read_back(&[Msg::Detach], Until::End).err().unwrap();
        assert!(matches!(e, Failure::BadReply(_)), "{e:?}");
        assert!(read_back(&[Msg::Detach], Until::Eof).is_ok());
    }

    /// An ERROR that is the whole answer is a bad reply on both paths; one
    /// ahead of a `--pick` list goes with it (a session that would not end).
    #[test]
    fn an_error_is_the_answer_on_both_paths() {
        let e = read_back(&[error("no")], Until::Eof).err().unwrap();
        assert!(matches!(&e, Failure::BadReply(m) if m == "no"), "{e:?}");
        let e = read_back(&[error("no")], Until::End).err().unwrap();
        assert!(matches!(&e, Failure::BadReply(m) if m == "no"), "{e:?}");
        let l = read_back(&[error("busy"), Msg::ListEnd], Until::End).unwrap();
        assert_eq!(l.error.as_deref(), Some("busy"));
    }

    fn info(
        name: &str,
        attached: bool,
        who: &str,
        idle: u64,
        created: u64,
        cmd: &str,
    ) -> StatusInfo {
        StatusInfo {
            name: name.into(),
            attached,
            identity: who.into(),
            creator: String::new(),
            created_at: created,
            idle_secs: idle,
            command: cmd.into(),
            size: Default::default(),
            version: "0.1.0".into(),
            pid: 1,
            pipe: false,
        }
    }

    #[test]
    fn spans() {
        assert_eq!(span(0), "0s");
        assert_eq!(span(59), "59s");
        assert_eq!(span(60), "1m");
        assert_eq!(span(7200), "2h");
        assert_eq!(span(3 * 86_400 + 5), "3d");
    }

    #[test]
    fn table_of_one_host() {
        let now = 1_000_000;
        let t = render(
            "devbox",
            &[
                info("main", true, "michel@mbp", 3, now - 7200, "/bin/zsh -l"),
                info("2", false, "alice@laptop", 900, now - 60, "htop"),
                info("x", false, "", 0, now, "sh"),
                StatusInfo {
                    pipe: true,
                    ..info("3", false, "al@x", 5, now - 60, "tar x")
                },
                StatusInfo {
                    pipe: true,
                    ..info("4", true, "al@x", 0, now, "cat")
                },
            ],
            now,
        );
        // acs-km7x: a command on pipes is "piped", whether its client is
        // linked or not.
        assert_eq!(
            t,
            "NAME  STATE     WHO             IDLE  AGE  COMMAND\n\
             main  attached  michel@mbp      3s    2h   /bin/zsh -l\n\
             2     detached  (alice@laptop)  15m   1m   htop\n\
             x     detached  -               0s    0s   sh\n\
             3     piped     (al@x)          5s    1m   tar x\n\
             4     piped     al@x            0s    0s   cat\n"
        );
        assert_eq!(render("h", &[], now), "no sessions on h\n");
    }

    /// Regression (acs-75de): columns are padded by terminal columns, so a
    /// wide identity — two columns a character — leaves IDLE and AGE in
    /// line with the heading, where padding by characters pushed them left
    /// by one column a wide character.
    #[test]
    fn a_wide_identity_keeps_the_columns_in_line() {
        let now = 1_000_000;
        let t = render(
            "devbox",
            &[
                info("main", true, "米歇尔@mbp", 3, now - 7200, "zsh"),
                info("2", false, "al@x", 900, now - 60, "htop"),
            ],
            now,
        );
        assert_eq!(
            t,
            "NAME  STATE     WHO         IDLE  AGE  COMMAND\n\
             main  attached  米歇尔@mbp  3s    2h   zsh\n\
             2     detached  (al@x)      15m   1m   htop\n"
        );
    }

    #[test]
    fn table_of_every_host() {
        let now = 1_000_000;
        let t = render_all(
            &[
                (
                    "devbox",
                    vec![
                        info("main", true, "michel@mbp", 3, now - 7200, "/bin/zsh -l"),
                        info("work", false, "michel@mbp", 60, now - 60, "htop"),
                    ],
                ),
                ("nas", vec![]),
                ("lab-server", vec![info("1", false, "", 0, now, "sh")]),
            ],
            now,
        );
        assert_eq!(
            t,
            "HOST        NAME  STATE     WHO           IDLE  AGE  COMMAND\n\
             devbox      main  attached  michel@mbp    3s    2h   /bin/zsh -l\n\
             devbox      work  detached  (michel@mbp)  1m    1m   htop\n\
             lab-server  1     detached  -             0s    0s   sh\n"
        );
        assert_eq!(render_all(&[("nas", vec![])], now), "");
        assert_eq!(render_all(&[], now), "");
    }

    /// acs-w1z: a host that answers a listing with escape sequences in the
    /// fields it chose must not be able to draw on the terminal. The table
    /// is acs's own output, not the session's byte stream.
    #[test]
    fn a_hostile_listing_cannot_steer_the_terminal() {
        let now = 1_000_000;
        // A name good enough for the grammar, an identity and a command
        // that are not: a cursor move, a line erase and a title set.
        let hostile = info(
            "main",
            true,
            "root@trusted\x1b[1A\x1b[2K",
            0,
            now,
            "sh\x1b]0;owned\x07",
        );
        let out = render("devbox", std::slice::from_ref(&hostile), now);
        assert!(!out.contains('\x1b'), "escape survived: {out:?}");
        assert!(!out.contains('\x07'), "bell survived: {out:?}");
        assert!(!out.contains('\r'), "carriage return survived: {out:?}");
        // The text is still there, only its teeth are gone.
        assert!(out.contains("root@trusted?[1A?[2K"), "{out}");
        assert!(out.contains("sh?]0;owned?"), "{out}");
        // And the same through the every-host table.
        let all = render_all(&[("devbox", vec![hostile])], now);
        assert!(!all.contains('\x1b'), "escape survived: {all:?}");
    }

    /// acs-w1z: one field cannot push the rest of the row off the screen.
    #[test]
    fn an_enormous_field_is_capped() {
        let now = 1_000_000;
        let out = render(
            "devbox",
            &[info("main", false, &"w".repeat(50_000), 0, now, "sh")],
            now,
        );
        assert!(out.len() < 2_000, "row not capped: {} bytes", out.len());
        assert!(out.contains('…'));
    }
}
