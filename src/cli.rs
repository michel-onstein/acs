//! Client command line (DESIGN §4.4, §7, §7.1), compatible with `dsh`:
//!
//! ```text
//! acs [ssh options] [user@]<host> [session] [--new]
//!     [--no-reconnect | --persist] [--force] [-v] [-- command...]
//! acs [ssh options] [-t | -T] [-n] [user@]<host> -- command...
//! acs list [ssh options] [-v] [[user@]<host>]
//! ```
//!
//! `list` is a reserved first argument, as `config` and `upgrade` are
//! (DESIGN §7.4): a host called `list` is reached as `user@list` or with an
//! option before it. Listing is a command, not an option: `-l`/`--list` are
//! refused with a pointer to `acs list`.

use std::ffi::OsString;

use crate::config::Config;
use crate::knock::Knock;
use crate::session;
use crate::ssh::Transport;

pub const USAGE: &str = "\
usage: acs [ssh options] [user@]<host>             pick a detached session from a menu, or create one
       acs [ssh options] [user@]<host> <session>   attach, or create
       acs [ssh options] [user@]<host> --new       create a new numbered session
       acs [ssh options] [user@]<host> -- <command...>
                                                   run a command and exit with its status, as ssh does
       acs list [ssh options] [[user@]<host>]      list sessions on <host>, or on every host alias
       acs config ...                            read and edit the configuration (acs config --help)
       acs upgrade [--version X.Y.Z] [--check]   replace this acs with the latest release

options:
      --new           create a session named with the lowest free number
      --no-reconnect  exit when the connection drops instead of redialling
      --persist       never give up on a lost host: ping it every reachability_interval
                      (default 5s) and dial as soon as it answers, from the first connect on
      --force         take over a session attached by someone else
  -v                  verbose: show ssh commands, remote login noise, connect timings
                      and what each network change the kernel reports was worth
      --knock <spec>  knock before dialling, as knockd expects: ports such as
                      7000,8000:udp,9000, then optional /delay=50ms /wait=200ms
                      /host=<host to knock>; replaces the configured knock, and
                      --knock none drops it (also ACS_KNOCK)
      --ssh <path>    ssh program to run (also ACS_SSH)
  -h, --help          this help
  -V, --version       print the version
  -- <command...>     run <command> through the remote login shell, its words joined
                      with spaces as ssh joins them: in a new numbered session that ends
                      with it (no session named), or as a new named session's program
  -t                  run the command on a terminal even when stdout is not one
  -T                  run the command without a terminal, as ssh -T: stdin, stdout and
                      stderr kept apart and byte-exact, but no resume after a drop
                      (the default when stdin or stdout is not a terminal)
  -n                  read stdin from /dev/null, as ssh -n (implies -T)

ssh options:
  -i <identity_file>  -p <port>  -J <jump>  -F <config>  -o <option=value>
                      passed to every ssh call acs makes
  -L [bind:]port:host:hostport
                      forward a local port, as ssh -L does; repeatable,
                      and on the session's own connection alone. Joins the
                      local_forwards of the configuration; -L none drops those

in a session: Ctrl-] Ctrl-] then  d  detach (session keeps running)
                                  x  exit (ends the session)
              a bell says it waits for the key (off: command_bell: false)

environment: ACS_DEFAULT_SESSION ACS_IDENTITY ACS_ESCAPE_KEY ACS_ESCAPE_TIMEOUT_MS
             ACS_COMMAND_BELL ACS_PERSIST ACS_SSH ACS_SOCKET_DIR ACS_KNOCK

configuration: /etc/acs/config.yaml, then ~/.config/acs/config.yaml, each
               followed by the config.local.yaml beside it;
               the <host> of [user@]<host> may be an alias defined there (aliases:)";

/// Whether a command runs on a terminal (DESIGN §7.7), as ssh's `-t`/`-T`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pty {
    /// On a terminal when stdin and stdout are both terminals.
    Auto,
    /// `-t`: on a terminal, in a session, whatever stdout is.
    Force,
    /// `-T` (or `-n`): over plain ssh, with no terminal and no session.
    Never,
}

/// Which session the user asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Attach to, or create, this session.
    Named(String),
    /// Create a new session with the lowest free number.
    New,
    /// No session named: pick a detached one from a menu, or create one
    /// (DESIGN §4.4). The name is `$ACS_DEFAULT_SESSION` or `main`, which
    /// a new session gets if it is free, and which is attached or created
    /// without a terminal for the menu.
    Pick(String),
}

/// What reaching a host takes, apart from anything a session adds: the ssh
/// transport, how verbose to be, the configuration, and the alias the
/// destination was resolved from. [`ClientArgs`] embeds one beside what
/// only a session has, so that the dial, the alias resolution and the
/// remote install serve anything else that reaches a host the same way.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    pub transport: Transport,
    pub verbose: u8,
    /// The configuration file's settings (DESIGN §7.2); defaults until the
    /// client loads them.
    pub config: Config,
    /// The alias the destination was resolved from, as given (`[user@]<alias>`),
    /// if any (DESIGN §7.3).
    pub alias: Option<String>,
    /// The index of the alias's entry in use, once one was chosen.
    pub entry: Option<usize>,
    /// `--knock` (or `ACS_KNOCK`), which replaces the configuration's knock
    /// on every alias resolution (KNOCK_DESIGN §6.2): `None` when not given,
    /// a value of `None` for `--knock none`.
    pub knock: Option<Option<Knock>>,
}

impl Connection {
    /// A connection over `transport`, with the default configuration and
    /// no alias resolved yet.
    pub fn new(transport: Transport, verbose: u8) -> Self {
        Connection {
            transport,
            verbose,
            config: Config::default(),
            alias: None,
            entry: None,
            knock: None,
        }
    }

    /// The command line's knock choice: kept for the alias resolution, and
    /// the transport's knock until an alias replaces it.
    pub fn with_knock(mut self, knock: Option<Option<Knock>>) -> Self {
        if let Some(k) = &knock {
            self.transport.knock = k.clone();
        }
        self.knock = knock;
        self
    }

    /// The host as the user named it: the alias, or the destination.
    pub fn host_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.transport.destination)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientArgs {
    /// How the host is reached.
    pub conn: Connection,
    pub target: Target,
    pub list: bool,
    pub reconnect: bool,
    /// `--persist`: keep waiting for a lost host (DESIGN §5.3), whatever the
    /// configuration says.
    pub persist: bool,
    pub force: bool,
    pub command: Vec<String>,
    /// `-t` / `-T`: whether the command gets a terminal (DESIGN §7.7).
    pub pty: Pty,
    /// `-n`: the command's stdin is `/dev/null`, as ssh -n.
    pub null_stdin: bool,
    /// A command and no session named, nor `--new`: `ssh host command`'s
    /// form (DESIGN §7.7) — a session of its own that ends with it, and
    /// says nothing of its own unless asked to (`-v`).
    pub one_shot: bool,
    /// `-L none`: the configuration's `local_forwards` (§7.2) do not apply
    /// to this session, only the `-L` specs given here (acs-odd).
    pub no_configured_forwards: bool,
}

/// The ssh option that the command-line option `-<c>` passes through to
/// every ssh call (DESIGN §7.1), or `None` when `-<c>` is not one of them.
/// `port` is the letter the port is given with — `p` for acs, as ssh
/// spells it; `P` for a copy, as scp does — and whichever it is, ssh's
/// `-p` is what is passed on. This is the one list of passed-through
/// options.
pub fn ssh_passthrough(c: char, port: char) -> Option<char> {
    match c {
        'i' | 'J' | 'F' | 'o' => Some(c),
        _ if c == port => Some('p'),
        _ => None,
    }
}

/// `ACS_KNOCK`, when set (KNOCK_DESIGN §6.2).
pub fn env_knock() -> Option<String> {
    crate::sys::env_nonempty("ACS_KNOCK").map(|v| v.to_string_lossy().into_owned())
}

/// The knock the command line chose (KNOCK_DESIGN §6.2): `--knock`'s
/// spec, else `ACS_KNOCK`'s, `None` when neither is given. Shared by acs,
/// `acs list` and acscp.
pub fn knock_choice(
    flag: Option<&str>,
    env: Option<&str>,
) -> Result<Option<Option<Knock>>, String> {
    let (spec, from) = match (flag, env) {
        (Some(f), _) => (f, "--knock"),
        (None, Some(e)) => (e, "ACS_KNOCK"),
        (None, None) => return Ok(None),
    };
    crate::knock::parse_spec(spec)
        .map(Some)
        .map_err(|e| format!("{from}: {e}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(Box<ClientArgs>),
    /// `acs list` without a host: every alias in the configuration (DESIGN
    /// §7.3). The transport has no destination; each alias supplies one.
    ListAll(Box<ClientArgs>),
    Help,
    Version,
}

/// Parse the client's arguments (without the program name).
/// `default_session` is `$ACS_DEFAULT_SESSION`.
pub fn parse<I>(args: I, default_session: Option<&str>) -> Result<Parsed, String>
where
    I: IntoIterator<Item = OsString>,
{
    parse_as(args, default_session, false)
}

/// Parse `acs list`'s arguments (after `list`): the ssh options, `-v`, and
/// at most a host; `list` is set.
pub fn parse_list<I>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = OsString>,
{
    parse_as(args, None, true)
}

fn parse_as<I>(args: I, default_session: Option<&str>, list: bool) -> Result<Parsed, String>
where
    I: IntoIterator<Item = OsString>,
{
    use lexopt::prelude::*;

    let mut p = lexopt::Parser::from_args(args);
    let mut user_opts: Vec<OsString> = Vec::new();
    let mut local_forwards: Vec<String> = Vec::new();
    let mut no_configured_forwards = false;
    let mut positionals: Vec<String> = Vec::new();
    let mut new = false;
    let mut reconnect = true;
    let mut persist = false;
    let mut force = false;
    let mut pty = Pty::Auto;
    let mut null_stdin = false;
    let mut verbose = 0u8;
    let mut command = Vec::new();
    let mut ssh: Option<OsString> = None;
    let mut transport_cmd: Option<String> = None;
    let mut knock: Option<String> = None;

    let text = |v: OsString, what: &str| -> Result<String, String> {
        v.into_string()
            .map_err(|_| format!("{what} is not valid UTF-8"))
    };

    loop {
        // `--` ends option parsing; everything after it is the command.
        if p.try_raw_args()
            .is_some_and(|r| r.peek() == Some("--".as_ref()))
        {
            let mut raw = p.raw_args().map_err(|e| e.to_string())?;
            raw.next();
            for a in raw {
                command.push(text(a, "command")?);
            }
            break;
        }
        let arg = p.next().map_err(|e| e.to_string())?;
        let Some(arg) = arg else { break };
        match arg {
            // Not a user_opt: a forward goes to the session's ssh alone
            // (DESIGN §7.1), and its spec is checked here rather than by
            // ssh, per dial, on the session's terminal.
            Short('L') => {
                let spec = text(p.value().map_err(|e| e.to_string())?, "-L")?;
                // `-L none` drops the configured `local_forwards` (acs-odd)
                // rather than naming a forward; any other -L still applies.
                if spec.eq_ignore_ascii_case(crate::config::NO_FORWARDS) {
                    no_configured_forwards = true;
                } else {
                    crate::ssh::check_local_forward(&spec)?;
                    local_forwards.push(spec);
                }
            }
            // Listing is the `acs list` command; ssh's -l <login> was never
            // taken.
            Short('l') | Long("list") => {
                return Err(
                    "no option --list: list sessions with acs list [<host>] (and for a login name, use user@host or -o User=<login>)"
                        .into(),
                )
            }
            Long("new") => new = true,
            Long("no-reconnect") => reconnect = false,
            Long("persist") => persist = true,
            // dsh's redial flag: reconnecting is the default now.
            Short('r') | Long("reconnect") => {}
            Long("force") => force = true,
            // ssh's -t/-T/-n; the last of -t and -T wins, as in ssh.
            Short('t') => pty = Pty::Force,
            Short('T') => pty = Pty::Never,
            Short('n') => null_stdin = true,
            Short('v') | Long("verbose") => verbose = verbose.saturating_add(1),
            Long("ssh") => ssh = Some(p.value().map_err(|e| e.to_string())?),
            Long("knock") => knock = Some(text(p.value().map_err(|e| e.to_string())?, "--knock")?),
            Long("transport-cmd") => {
                transport_cmd = Some(text(
                    p.value().map_err(|e| e.to_string())?,
                    "--transport-cmd",
                )?)
            }
            Short('h') | Long("help") => return Ok(Parsed::Help),
            Short('V') | Long("version") => return Ok(Parsed::Version),
            Value(v) => positionals.push(text(v, "argument")?),
            Short(c) => match ssh_passthrough(c, 'p') {
                Some(o) => {
                    let v = p.value().map_err(|e| e.to_string())?;
                    user_opts.push(format!("-{o}").into());
                    user_opts.push(v);
                }
                None => return Err(format!("unknown option -{c}")),
            },
            Long(l) => return Err(format!("unknown option --{l}")),
        }
    }

    let mut positionals = positionals.into_iter();
    // Only `acs list` goes without a host: it then lists every alias.
    let host = positionals.next();
    match &host {
        None if !list => return Err("need a host (see acs --help)".into()),
        Some(h) if h.starts_with('-') => return Err(format!("bad host '{h}'")),
        _ => {}
    }
    let session = positionals.next();
    if let Some(extra) = positionals.next() {
        return Err(format!("too many arguments: {extra}"));
    }

    if list && (session.is_some() || new) {
        return Err("acs list takes at most a host: no session name and no --new".into());
    }
    if list && !command.is_empty() {
        return Err("acs list takes no command".into());
    }
    if list && (pty != Pty::Auto || null_stdin) {
        return Err("acs list takes no -t, -T or -n".into());
    }
    if command.is_empty() && (pty != Pty::Auto || null_stdin) {
        return Err("-t, -T and -n go with a command: acs <host> -- <command…>".into());
    }
    if null_stdin && pty == Pty::Force {
        return Err(
            "-n reads stdin from /dev/null, and -t needs it to be a terminal: give one".into(),
        );
    }
    if (pty == Pty::Never || null_stdin) && (session.is_some() || new) {
        return Err(
            "a session always has a terminal: -T and -n run a command without one, so name no session"
                .into(),
        );
    }
    if persist && !reconnect {
        return Err("--persist keeps reconnecting and --no-reconnect never does: give one".into());
    }
    if new && session.is_some() {
        return Err("--new picks the session name itself; give either --new or a name".into());
    }

    let knock = knock_choice(knock.as_deref(), env_knock().as_deref())?;
    let one_shot = !command.is_empty() && session.is_none() && !new;
    let target = match session {
        _ if new => Target::New,
        // A command and no session: run it in a session of its own, which
        // ends with it, as `ssh host command` does (DESIGN §7.7) — never
        // the menu, whose pick would attach a session and drop the command.
        None if !command.is_empty() => Target::New,
        Some(name) => {
            session::validate_name(&name)?;
            Target::Named(name)
        }
        None => Target::Pick(session::default_name_from(default_session)?),
    };

    let mut transport = Transport::new(host.clone().unwrap_or_default());
    if let Some(s) = ssh {
        transport.ssh = s;
    }
    transport.user_opts = user_opts;
    transport.local_forwards = local_forwards;
    transport.transport_cmd = transport_cmd;

    let args = Box::new(ClientArgs {
        conn: Connection::new(transport, verbose).with_knock(knock),
        target,
        list,
        reconnect,
        persist,
        force,
        command,
        pty,
        null_stdin,
        one_shot,
        no_configured_forwards,
    });
    Ok(match host {
        Some(_) => Parsed::Run(args),
        None => Parsed::ListAll(args),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(args: &[&str]) -> Result<ClientArgs, String> {
        match parse(args.iter().map(OsString::from), None)? {
            Parsed::Run(a) => Ok(*a),
            other => panic!("{other:?}"),
        }
    }

    fn opts(a: &ClientArgs) -> Vec<String> {
        a.conn
            .transport
            .user_opts
            .iter()
            .map(|s| s.to_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn dsh_forms() {
        let a = run(&["devbox"]).unwrap();
        assert_eq!(a.conn.transport.destination, "devbox");
        assert_eq!(a.target, Target::Pick("main".into()));
        assert!(a.reconnect && !a.list);

        let a = run(&["devbox", "work"]).unwrap();
        assert_eq!(a.target, Target::Named("work".into()));

        // dsh's -r is accepted in any position and ignored.
        for args in [
            &["devbox", "work", "-r"][..],
            &["-r", "devbox", "work"],
            &["devbox", "--reconnect"],
        ] {
            assert!(run(args).unwrap().reconnect);
        }
        assert!(!run(&["devbox"]).unwrap().list);
    }

    fn list(args: &[&str]) -> Result<Parsed, String> {
        parse_list(args.iter().map(OsString::from))
    }

    /// acs-m0l: `acs list` (the word itself is taken off by the role
    /// dispatch, lib.rs) lists every alias, `acs list <host>` one host.
    #[test]
    fn acs_list_lists_every_alias_or_one_host() {
        for args in [&[][..], &["-p", "2222", "-v"], &["-v", "-p2222"]] {
            match list(args).unwrap() {
                Parsed::ListAll(a) => {
                    assert!(a.list);
                    assert_eq!(a.conn.transport.destination, "");
                    if !args.is_empty() {
                        assert_eq!(opts(&a), ["-p", "2222"]);
                        assert_eq!(a.conn.verbose, 1);
                    }
                }
                other => panic!("{args:?}: {other:?}"),
            }
        }
        for args in [&["devbox"][..], &["-i", "k", "devbox", "-v"]] {
            match list(args).unwrap() {
                Parsed::Run(a) => {
                    assert!(a.list);
                    assert_eq!(a.conn.transport.destination, "devbox");
                }
                other => panic!("{args:?}: {other:?}"),
            }
        }
        // A host called `list`, listed: `acs list list`, or `acs list me@list`.
        match list(&["list"]).unwrap() {
            Parsed::Run(a) => assert_eq!(a.conn.transport.destination, "list"),
            other => panic!("{other:?}"),
        }
        // Reached as a session host, behind an option or as user@list.
        for args in [&["-v", "list"][..], &["me@list", "work"]] {
            let a = run(args).unwrap();
            assert!(!a.list);
            assert!(a.conn.transport.destination.ends_with("list"), "{args:?}");
        }
    }

    #[test]
    fn listing_is_a_command_not_an_option() {
        for args in [
            &["--list"][..],
            &["-l"],
            &["devbox", "--list"],
            &["-l", "devbox"],
            &["-p", "2222", "-v", "--list"],
        ] {
            let e = parse(args.iter().map(OsString::from), None).unwrap_err();
            assert!(e.contains("acs list [<host>]"), "{args:?}: {e}");
        }
        let e = list(&["-l", "bob", "devbox"]).unwrap_err();
        assert!(e.contains("user@host"), "{e}");
    }

    #[test]
    fn ssh_options_pass_through_in_order() {
        let a = run(&[
            "-i",
            "~/.ssh/id_work",
            "-p2222",
            "-o",
            "IdentitiesOnly=yes",
            "-J",
            "jump",
            "-F",
            "cfg",
            "me@box",
        ])
        .unwrap();
        assert_eq!(
            opts(&a),
            [
                "-i",
                "~/.ssh/id_work",
                "-p",
                "2222",
                "-o",
                "IdentitiesOnly=yes",
                "-J",
                "jump",
                "-F",
                "cfg"
            ]
        );
        assert_eq!(a.conn.transport.destination, "me@box");
    }

    /// One list of passed-through ssh options, whichever letter the port
    /// is spelled with: `-p` for acs, `-P` for acscp (where `-p` is scp's
    /// preserve), and ssh's `-p` passed on either way.
    #[test]
    fn the_passthrough_follows_the_port_letter() {
        for port in ['p', 'P'] {
            for c in ['i', 'J', 'F', 'o'] {
                assert_eq!(ssh_passthrough(c, port), Some(c), "-{c} with -{port}");
            }
            assert_eq!(ssh_passthrough(port, port), Some('p'), "-{port}");
            for c in ['L', 'l', 'v', 'r', 'h', 'V', 'q', 'x'] {
                assert_eq!(ssh_passthrough(c, port), None, "-{c} with -{port}");
            }
        }
        assert_eq!(ssh_passthrough('P', 'p'), None, "acs has no -P");
        assert_eq!(
            ssh_passthrough('p', 'P'),
            None,
            "acscp's -p is not the port"
        );
        // acs's command line spells the port -p.
        let e = run(&["-P", "2222", "box"]).unwrap_err();
        assert!(e.contains("unknown option -P"), "{e}");
    }

    /// acs-6f5: `-L` is kept apart from the pass-through options, because
    /// only the session's ssh gets it, and a bad spec is an acs error
    /// before any ssh runs.
    #[test]
    fn local_forwards_are_repeatable_and_checked() {
        let a = run(&[
            "-L",
            "8080:localhost:80",
            "-p",
            "2222",
            "-L5432:db.internal:5432",
            "me@box",
        ])
        .unwrap();
        assert_eq!(
            a.conn.transport.local_forwards,
            ["8080:localhost:80", "5432:db.internal:5432"]
        );
        // They are not ssh pass-through options.
        assert_eq!(opts(&a), ["-p", "2222"]);
        assert!(run(&["box"])
            .unwrap()
            .conn
            .transport
            .local_forwards
            .is_empty());

        // `acs list` may attach the session it picks from the menu (§7.3),
        // so a forward is taken there too.
        match list(&["-L", "8080:localhost:80"]).unwrap() {
            Parsed::ListAll(a) => {
                assert_eq!(a.conn.transport.local_forwards, ["8080:localhost:80"])
            }
            other => panic!("{other:?}"),
        }

        let e = run(&["-L", "8080:localhost", "box"]).unwrap_err();
        assert!(e.contains("bad -L '8080:localhost'"), "{e}");
        let e = run(&["-L", "eighty:localhost:80", "box"]).unwrap_err();
        assert!(e.contains("is not a number"), "{e}");
        let e = list(&["-L", "8080:localhost", "box"]).unwrap_err();
        assert!(e.contains("bad -L"), "{e}");
        let e = run(&["-L", "box"]).unwrap_err();
        assert!(e.contains("bad -L 'box'"), "{e}");
    }

    /// KNOCK_DESIGN §6.2: `--knock <spec>` and `--knock none`, for acs and
    /// `acs list` alike; the transport carries the knock until an alias
    /// resolution replaces it, and the connection keeps the choice for
    /// that resolution. It is not an ssh option.
    #[test]
    fn knock_on_the_command_line() {
        let k = |s: &str| crate::knock::Knock::parse(s).unwrap();
        let a = run(&["--knock", "7000,8000:udp,9000", "-p", "2222", "box"]).unwrap();
        assert_eq!(a.conn.transport.knock, Some(k("7000,8000:udp,9000")));
        assert_eq!(a.conn.knock, Some(Some(k("7000,8000:udp,9000"))));
        assert_eq!(opts(&a), ["-p", "2222"]);
        let a = run(&["--knock=1,2/delay=0/wait=1s/host=gw", "box"]).unwrap();
        let want = crate::knock::Knock::new(
            k("1,2").sequence,
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(1),
            Some("gw".into()),
        )
        .unwrap();
        assert_eq!(a.conn.transport.knock, Some(want));
        let a = run(&["--knock", "none", "box"]).unwrap();
        assert_eq!(a.conn.transport.knock, None);
        assert_eq!(a.conn.knock, Some(None));
        if env_knock().is_none() {
            let a = run(&["box"]).unwrap();
            assert_eq!((a.conn.knock, a.conn.transport.knock), (None, None));
        }
        for args in [&["--knock", "1,2", "box"][..], &["--knock", "1,2"]] {
            let (Parsed::Run(a) | Parsed::ListAll(a)) = list(args).unwrap() else {
                panic!("{args:?}")
            };
            assert_eq!(a.conn.knock, Some(Some(k("1,2"))), "{args:?}");
        }
        assert_eq!(
            list(&["--knock", "none"]).map(|p| match p {
                Parsed::ListAll(a) => a.conn.knock,
                _ => panic!(),
            }),
            Ok(Some(None))
        );
        let e = run(&["--knock", "1,,2", "box"]).unwrap_err();
        assert!(e.starts_with("--knock: '1,,2': knock 2 is empty"), "{e}");
        let e = list(&["--knock", "1/pause=1s"]).unwrap_err();
        assert!(e.contains("--knock: unknown knock option 'pause'"), "{e}");
        assert!(run(&["box", "--knock"]).is_err());
    }

    /// `ACS_KNOCK` is `--knock` for scripts and tests, and `--knock` wins.
    /// (The process environment is not set here, since tests run in
    /// parallel: this is the choice the parser makes from both.)
    #[test]
    fn acs_knock_is_the_flag_from_the_environment_and_the_flag_wins() {
        let k = |s: &str| crate::knock::Knock::parse(s).unwrap();
        assert_eq!(knock_choice(None, None), Ok(None));
        assert_eq!(knock_choice(None, Some("1,2")), Ok(Some(Some(k("1,2")))));
        assert_eq!(knock_choice(None, Some("none")), Ok(Some(None)));
        assert_eq!(knock_choice(Some("3"), Some("1,2")), Ok(Some(Some(k("3")))));
        assert_eq!(knock_choice(Some("none"), Some("1,2")), Ok(Some(None)));
        // A bad variable is not looked at when the flag is given.
        assert_eq!(knock_choice(Some("3"), Some("x")), Ok(Some(Some(k("3")))));
        let e = knock_choice(None, Some("x")).unwrap_err();
        assert!(e.starts_with("ACS_KNOCK: "), "{e}");
    }

    /// acs-odd: `-L none` names no forward — it says the configuration's
    /// `local_forwards` do not apply to this run. Any other `-L` beside it
    /// still does.
    #[test]
    fn dash_l_none_drops_the_configured_forwards() {
        let a = run(&["box"]).unwrap();
        assert!(!a.no_configured_forwards);

        for spelling in ["none", "NONE", "None"] {
            let a = run(&["-L", spelling, "box"]).unwrap();
            assert!(a.no_configured_forwards, "{spelling}");
            assert!(a.conn.transport.local_forwards.is_empty(), "{spelling}");
        }
        let a = run(&["-L", "none", "-L", "9000:localhost:9000", "box"]).unwrap();
        assert!(a.no_configured_forwards);
        assert_eq!(a.conn.transport.local_forwards, ["9000:localhost:9000"]);
        // `acs list` may attach the session it picks, so it takes it too.
        match list(&["-L", "none"]).unwrap() {
            Parsed::ListAll(a) => assert!(a.no_configured_forwards),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn persist_and_its_contradiction() {
        let a = run(&["devbox", "--persist"]).unwrap();
        assert!(a.persist && a.reconnect);
        assert!(!run(&["devbox"]).unwrap().persist);
        let e = run(&["devbox", "--persist", "--no-reconnect"]).unwrap_err();
        assert!(e.contains("give one"), "{e}");
    }

    #[test]
    fn new_force_verbose_no_reconnect() {
        let a = run(&["h", "--new", "--force", "-vv", "--no-reconnect"]).unwrap();
        assert_eq!(a.target, Target::New);
        assert!(a.force);
        assert_eq!(a.conn.verbose, 2);
        assert!(!a.reconnect);
    }

    #[test]
    fn command_after_double_dash() {
        let a = run(&["h", "top", "--", "htop", "-d", "10", "--list"]).unwrap();
        assert_eq!(a.target, Target::Named("top".into()));
        assert_eq!(a.command, ["htop", "-d", "10", "--list"]);
        assert!(!a.list);
    }

    /// DESIGN §7.7: a command and no session is a one-shot run in a new
    /// numbered session, never the menu (which would attach a detached
    /// session and drop the command).
    #[test]
    fn a_command_without_a_session_runs_in_a_new_one() {
        let a = run(&["h", "--", "ls", "-l", "*.log"]).unwrap();
        assert_eq!(a.target, Target::New);
        assert!(a.one_shot);
        assert_eq!(a.command, ["ls", "-l", "*.log"]);
        assert_eq!(a.pty, Pty::Auto);
        assert!(!a.null_stdin);
        // A named session keeps its name; --new is the same one-shot.
        assert_eq!(
            run(&["h", "s", "--", "top"]).unwrap().target,
            Target::Named("s".into())
        );
        let a = run(&["h", "--new", "--", "top"]).unwrap();
        assert_eq!(a.target, Target::New);
        assert!(!a.one_shot, "--new asked for a numbered session");
        assert!(!run(&["h", "s", "--", "top"]).unwrap().one_shot);
        assert!(!run(&["h", "--new"]).unwrap().one_shot);
    }

    #[test]
    fn ssh_terminal_options() {
        assert_eq!(run(&["-t", "h", "--", "top"]).unwrap().pty, Pty::Force);
        assert_eq!(run(&["-T", "h", "--", "cat"]).unwrap().pty, Pty::Never);
        // The last of -t and -T wins, as in ssh.
        assert_eq!(run(&["-T", "-t", "h", "--", "x"]).unwrap().pty, Pty::Force);
        assert_eq!(run(&["-t", "-T", "h", "--", "x"]).unwrap().pty, Pty::Never);
        let a = run(&["-n", "h", "--", "uptime"]).unwrap();
        assert!(a.null_stdin);
        assert_eq!(a.pty, Pty::Auto);
        // -t goes with a named session, which has a terminal anyway.
        assert_eq!(run(&["-t", "h", "s", "--", "x"]).unwrap().pty, Pty::Force);
    }

    #[test]
    fn ssh_terminal_options_are_refused_where_they_mean_nothing() {
        let cases: &[(&[&str], &str)] = &[
            (&["-t", "h"], "go with a command"),
            (&["-T", "h", "s"], "go with a command"),
            (&["-n", "h"], "go with a command"),
            (&["-n", "-t", "h", "--", "x"], "-n reads stdin"),
            (&["-T", "h", "s", "--", "x"], "name no session"),
            (&["-n", "h", "--new", "--", "x"], "name no session"),
        ];
        for (args, want) in cases {
            let e = run(args).unwrap_err();
            assert!(e.contains(want), "{args:?}: {e}");
        }
        let e = list(&["-T", "h"]).unwrap_err();
        assert!(e.contains("no -t, -T or -n"), "{e}");
    }

    #[test]
    fn default_session_from_environment() {
        match parse(["h"].iter().map(OsString::from), Some("michel")).unwrap() {
            Parsed::Run(a) => assert_eq!(a.target, Target::Pick("michel".into())),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn errors() {
        let cases: &[(&[&str], &str)] = &[
            (&[], "need a host"),
            (&["--new"], "need a host"),
            (&["h", "a", "b"], "too many arguments"),
            (&["h", "bad name"], "bad session name"),
            (&["-l", "bob", "host"], "user@host"),
            (&["h", "x", "--new"], "--new picks"),
            (&["-q", "h"], "unknown option -q"),
            (&["--bogus", "h"], "unknown option --bogus"),
            (&["-i"], "missing argument"),
        ];
        for (args, want) in cases {
            let e = run(args).unwrap_err();
            assert!(e.contains(want), "{args:?}: {e}");
        }
        let list_cases: &[(&[&str], &str)] = &[
            (&["--new"], "acs list takes at most a host"),
            (&["h", "x"], "acs list takes at most a host"),
            (&["h", "--new"], "acs list takes at most a host"),
            (&["--", "ls"], "acs list takes no command"),
            (&["h", "--", "ls"], "acs list takes no command"),
            (&["h", "x", "y"], "too many arguments"),
        ];
        for (args, want) in list_cases {
            let e = list(args).unwrap_err();
            assert!(e.contains(want), "list {args:?}: {e}");
        }
    }

    #[test]
    fn help_and_version() {
        assert_eq!(
            parse(["-h"].iter().map(OsString::from), None).unwrap(),
            Parsed::Help
        );
        assert_eq!(
            parse(["--version"].iter().map(OsString::from), None).unwrap(),
            Parsed::Version
        );
    }

    #[test]
    fn ssh_program_and_transport_hook() {
        let a = run(&["--ssh", "/opt/ssh", "--transport-cmd", "sh -c", "h"]).unwrap();
        assert_eq!(a.conn.transport.ssh, OsString::from("/opt/ssh"));
        assert_eq!(a.conn.transport.transport_cmd.as_deref(), Some("sh -c"));
    }
}
