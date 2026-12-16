//! Building every ssh invocation (DESIGN §3, §7.1) and the remote prelude
//! that finds or asks for the acs binary (DESIGN §8).

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;

/// Options the session transport depends on. They come before the user's so
/// they win: ssh keeps the first value it sees for an option.
pub const TRANSPORT_OPTS: &[&str] = &["-T", "-e", "none", "-o", "ServerAliveInterval=0"];

/// The session's connect timeout, after [`TRANSPORT_OPTS`]: a redial into
/// a dead network must fail fast so the client returns to its backoff wait,
/// where the command keys work.
///
/// **Not given through a proxy** (acs-7sti, DESIGN §3): OpenSSH applies
/// `ConnectTimeout` to the banner exchange as well as the connect, and
/// behind a `ProxyJump` or `ProxyCommand` the banner only arrives once the
/// jump host has logged in — so the 10 s would cover a person typing the
/// jump host's password. There acs's own dial deadlines bound the dial.
pub const CONNECT_TIMEOUT_OPTS: &[&str] = &["-o", "ConnectTimeout=10"];

/// How long `ssh -G` may take to say where a session dial goes
/// ([`Transport::route`]). It reads files and runs nothing that touches
/// the network — unless the user's config has a `Match exec`.
const PROXY_CHECK: std::time::Duration = std::time::Duration::from_secs(2);

/// Which addresses ssh connects to: `ssh -G`'s `addressfamily`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AddressFamily {
    /// IPv4 and IPv6 alike (`any`, and anything ssh -G does not name).
    #[default]
    Any,
    /// IPv4 only (`inet`).
    Inet,
    /// IPv6 only (`inet6`).
    Inet6,
}

/// Where ssh dials a destination, as `ssh -G` says with the command line's
/// options (KNOCK_DESIGN §3.2): the one parse of its output, read by the
/// proxy check (acs-7sti), `reachability_tcp` (acs-fbes) and the knock.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Route {
    /// `hostname`: the name or address ssh connects to.
    pub hostname: Option<String>,
    /// `port`: the port ssh connects to.
    pub port: Option<u16>,
    /// `addressfamily`.
    pub addressfamily: AddressFamily,
    /// `bindaddress`: the source address ssh binds, when one is set.
    pub bindaddress: Option<String>,
    /// `bindinterface`: the interface ssh binds, when one is set.
    pub bindinterface: Option<String>,
    /// A `proxyjump` or `proxycommand` other than `none` is set: ssh
    /// reaches the host through another one.
    pub proxied: bool,
    /// That proxy as messages name it: `ProxyJump <jump host>`, or
    /// `a ProxyCommand` (KNOCK_DESIGN §5).
    pub proxy: Option<String>,
}

impl Route {
    /// The route in `ssh -G` output. A line it does not know, or a value
    /// that does not parse, leaves its field as the default.
    pub fn parse(out: &str) -> Route {
        let mut r = Route::default();
        for line in out.lines() {
            let Some((key, v)) = line.split_once(' ') else {
                continue;
            };
            let v = v.trim();
            match key {
                "hostname" => r.hostname = Some(v.to_string()),
                "port" => r.port = v.parse().ok(),
                "addressfamily" => {
                    r.addressfamily = match v {
                        "inet" => AddressFamily::Inet,
                        "inet6" => AddressFamily::Inet6,
                        _ => AddressFamily::Any,
                    }
                }
                "bindaddress" => r.bindaddress = Some(v.to_string()),
                "bindinterface" => r.bindinterface = Some(v.to_string()),
                "proxyjump" | "proxycommand" if v != "none" => {
                    r.proxied = true;
                    if key == "proxyjump" {
                        r.proxy = Some(format!("ProxyJump {v}"));
                    } else if r.proxy.is_none() {
                        r.proxy = Some("a ProxyCommand".into());
                    }
                }
                _ => {}
            }
        }
        r
    }

    /// Run `ssh -G` — `ssh`, then `opts`, then `-- dest` — and parse what it
    /// says, within `deadline`. `None` where it fails, exits non-zero or is
    /// slower than that.
    pub fn read(
        ssh: &OsStr,
        opts: &[OsString],
        dest: &str,
        deadline: std::time::Duration,
    ) -> Option<Route> {
        let mut c = Command::new(ssh);
        c.arg("-G")
            .args(opts)
            .args([OsStr::new("--"), OsStr::new(dest)])
            .stdout(std::process::Stdio::piped());
        crate::alias::run_until(c, deadline)
            .filter(|(code, _)| *code == 0)
            .map(|(_, out)| Route::parse(&String::from_utf8_lossy(&out)))
    }
}

/// No multiplexer at all: this connection is its own, and looks at no
/// control socket — neither the user's nor acs's (DESIGN §3). Every redial
/// gets these, so a reconnect can never wait on a dead master.
pub const NO_CONTROL_OPTS: &[&str] = &["-o", "ControlMaster=no", "-o", "ControlPath=none"];

/// Options for side calls (`acs list`, install): no pty and no escape char.
pub const SIDE_OPTS: &[&str] = &["-T", "-e", "none"];

/// Side calls made to several hosts at once (`acs list`, DESIGN §7.3): no
/// ssh may ask for a password or a host key on the shared terminal, and a
/// dead host must fail within the time the others take to answer.
pub const BATCH_OPTS: &[&str] = &[
    "-T",
    "-e",
    "none",
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=10",
];

/// Which kind of ssh call to build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Call {
    /// The session's first connection: it may join or start the master acs
    /// keeps for the host (`mux.rs`, DESIGN §3).
    Session,
    /// A redial after a lost link: the same options as [`Call::Session`],
    /// but never multiplexed — a reconnect must not wait on a master whose
    /// connection is the one that just died.
    Redial,
    /// `acs list <host>`, the remote install, ending a session from the
    /// menu: one host, and the master is reused.
    Side,
    /// `acs list` over every alias (DESIGN §7.3): many hosts at once. It
    /// joins a master acs already has up for the host (`ControlMaster=no`)
    /// and never starts one (acs-hmv).
    Batch,
}

impl Call {
    /// Whether this call carries the session's own options: the forwards,
    /// and the liveness and connect timeouts §3 sets.
    fn is_session(self) -> bool {
        matches!(self, Call::Session | Call::Redial)
    }
}

/// Everything needed to reach a host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transport {
    /// The ssh program (`--ssh`, `ACS_SSH`, default `ssh`).
    pub ssh: OsString,
    /// The user's `-i`/`-p`/`-J`/`-F`/`-o` options, flag and value pairs in
    /// the order given.
    pub user_opts: Vec<OsString>,
    /// `[user@]host`.
    pub destination: String,
    /// The configuration's key for the destination (DESIGN §7.3), passed as
    /// `-i` unless the user's options name one: the command line wins.
    pub identity_file: Option<String>,
    /// `-L` specs, in the order given, passed only to the session's ssh
    /// (DESIGN §7.1): the side and batch calls run their own ssh, and a
    /// forward on those would have several of them binding one local port.
    pub local_forwards: Vec<String>,
    /// Test hook: run this (split on whitespace) with the remote command as
    /// its last argument instead of ssh (DESIGN §9.1).
    pub transport_cmd: Option<String>,
    /// The ssh master acs keeps for this host, once `mux::configure` has
    /// found somewhere safe to keep its socket (acs-9n3). `None` — the
    /// default, and whatever acs cannot vouch for — dials exactly as §3
    /// always did.
    pub mux: Option<crate::mux::Mux>,
    /// Where ssh dials the destination, as `ssh -G` said for this dial.
    /// Set per session dial by [`Transport::for_dial`]; `None` — no dial
    /// yet, a call that does not ask, or an `ssh -G` that failed — reads
    /// as not proxied, which keeps the connect timeout.
    pub route: Option<Route>,
    /// The knock to send before a dial that opens a connection
    /// (KNOCK_DESIGN §6): the command line's `--knock` or `ACS_KNOCK`, else
    /// the resolved alias entry's, else its alias's. `None` knocks nothing.
    pub knock: Option<crate::knock::Knock>,
    /// The jump chain an alias's `tunnel_via` reaches the destination
    /// through (acs-s9hl), passed as `-J` unless the user's options name a
    /// proxy of their own: the command line wins, and ssh takes one `-J`.
    pub jump: Option<String>,
}

/// The ssh program when the command line names none: `ACS_SSH`, else
/// `ssh`.
pub fn program() -> OsString {
    crate::sys::env_nonempty("ACS_SSH").unwrap_or_else(|| "ssh".into())
}

impl Transport {
    pub fn new(destination: impl Into<String>) -> Self {
        Transport {
            ssh: program(),
            user_opts: Vec::new(),
            destination: destination.into(),
            identity_file: None,
            local_forwards: Vec::new(),
            transport_cmd: None,
            mux: None,
            route: None,
            knock: None,
            jump: None,
        }
    }

    /// The options every ssh this transport runs is given: the user's,
    /// then the `-J` of an alias's `tunnel_via` — left out when the user's
    /// own options name a proxy, since ssh refuses a second `-J`.
    pub fn opts(&self) -> Vec<OsString> {
        let mut v = self.user_opts.clone();
        if let Some(j) = self.jump.as_ref().filter(|_| !self.user_proxy()) {
            v.push("-J".into());
            v.push(j.into());
        }
        v
    }

    /// Whether the user's options name a proxy: `-J`, or `-o ProxyJump`
    /// or `-o ProxyCommand`.
    pub fn user_proxy(&self) -> bool {
        self.user_names("-J", &["ProxyJump", "ProxyCommand"])
    }

    /// Whether the user's options hold `flag`, or an `-o` setting one of
    /// `keys` (in any case, as ssh reads them).
    fn user_names(&self, flag: &str, keys: &[&str]) -> bool {
        self.user_opts.chunks(2).any(|p| match p {
            [f, _] if f == flag => true,
            [f, v] if f == "-o" => v.to_str().is_some_and(|o| {
                o.trim_start()
                    .split(|c: char| c == '=' || c.is_whitespace())
                    .next()
                    .is_some_and(|k| keys.iter().any(|w| k.eq_ignore_ascii_case(w)))
            }),
            _ => false,
        })
    }

    /// Where ssh dials the destination, as `ssh -G` says with the user's
    /// options — so a `-J` or `-o ProxyJump=…` on the command line counts
    /// as much as the user's ssh_config (acs-7sti). `None` where `ssh -G`
    /// fails or takes longer than [`PROXY_CHECK`].
    pub fn route(&self) -> Option<Route> {
        Route::read(&self.ssh, &self.opts(), &self.destination, PROXY_CHECK)
    }

    /// Whether this dial goes through a `ProxyJump` or a `ProxyCommand`,
    /// so its session calls go without [`CONNECT_TIMEOUT_OPTS`]. `false`
    /// without a route: the connect timeout then stays, as it always was.
    pub fn proxied(&self) -> bool {
        self.route.as_ref().is_some_and(|r| r.proxied)
    }

    /// This transport as a dial of kind `call` uses it: a session's dial,
    /// made by ssh, learns where it goes now — an alias may have moved the
    /// destination since the last dial.
    ///
    /// `knocking`: this dial knocks first (KNOCK_DESIGN §3.2), and so asks
    /// whatever the call — a side or batch call, even the test transport —
    /// since the knock goes where ssh connects. A call that does not knock
    /// asks nothing new.
    pub fn for_dial(&self, call: Call, knocking: bool) -> Transport {
        let mut tr = self.clone();
        if knocking || (call.is_session() && self.transport_cmd.is_none()) {
            tr.route = self.route();
        }
        tr
    }

    /// Whether the user's options name a key: `-i`, or `-o IdentityFile`.
    pub fn user_identity(&self) -> bool {
        self.user_names("-i", &["IdentityFile"])
    }

    /// Program and arguments for a call running `remote` on the host.
    pub fn argv(&self, call: Call, remote: &str) -> Vec<OsString> {
        if let Some(cmd) = &self.transport_cmd {
            let mut v: Vec<OsString> = cmd.split_whitespace().map(OsString::from).collect();
            v.push(remote.into());
            return v;
        }
        let mut v = vec![self.ssh.clone()];
        let fixed = match call {
            Call::Session | Call::Redial => TRANSPORT_OPTS,
            Call::Side => SIDE_OPTS,
            Call::Batch => BATCH_OPTS,
        };
        v.extend(fixed.iter().map(OsString::from));
        if call.is_session() && !self.proxied() {
            v.extend(CONNECT_TIMEOUT_OPTS.iter().map(OsString::from));
        }
        v.extend(self.control_opts(call));
        v.extend(self.opts());
        // The user's session, and nothing else, gets the forwards: the side
        // and batch calls are separate ssh processes, and several of them
        // binding one local port is noise at best (DESIGN §7.1).
        if call.is_session() {
            for spec in &self.local_forwards {
                v.push("-L".into());
                v.push(spec.into());
            }
        }
        if let Some(key) = self.effective_identity() {
            v.push("-i".into());
            v.push(key.into());
        }
        // `--` keeps a destination starting with `-` from being an option.
        v.push("--".into());
        v.push(self.destination.clone().into());
        v.push(remote.into());
        v
    }

    pub fn command(&self, call: Call, remote: &str) -> Command {
        let argv = self.argv(call, remote);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    }

    /// The key this call actually passes: the configured one, unless the
    /// user's options name a key of their own (DESIGN §7.1).
    pub fn effective_identity(&self) -> Option<&str> {
        self.identity_file
            .as_deref()
            .filter(|_| !self.user_identity())
    }

    /// Whether a call of this kind uses acs's own master (`mux.rs`). Every
    /// call but a redial may, which must have its own connection; a batch
    /// call only ever joins one (see [`Transport::control_opts`]), and is
    /// given a master only where one is up (`mux::join`).
    pub fn multiplexes(&self, call: Call) -> bool {
        self.mux.is_some() && call != Call::Redial && self.control_path().is_some()
    }

    /// Where acs's master for this destination listens, if it has one.
    /// `None` also when the path would not fit in a `sockaddr_un`, which
    /// ssh would silently truncate into somebody else's name.
    pub fn control_path(&self) -> Option<PathBuf> {
        let p = self.mux.as_ref()?.dir.join(crate::mux::socket_name(self));
        (p.as_os_str().len() <= crate::sys::max_socket_path()).then_some(p)
    }

    /// The control-socket options for this call: acs's master, or the
    /// opt-out §3 has always used, or — for a side or batch call with no
    /// master — nothing, leaving the user's own multiplexing alone.
    ///
    /// A batch call joins and never starts (acs-hmv): `ControlMaster=no`
    /// with the path set uses the master that is there, and ssh dials on
    /// its own where none is — no dozen masters behind one listing, and no
    /// race between calls that would each decide to be the master.
    fn control_opts(&self, call: Call) -> Vec<OsString> {
        match (self.multiplexes(call), call) {
            (true, Call::Batch) => {
                let mut v = Vec::new();
                v.extend(crate::mux::opt("ControlMaster", "no"));
                v.extend(crate::mux::opt("ControlPath", self.control_path().unwrap()));
                v
            }
            (true, _) => {
                let (m, path) = (self.mux.as_ref().unwrap(), self.control_path().unwrap());
                let mut v = Vec::new();
                v.extend(crate::mux::opt("ControlMaster", "auto"));
                v.extend(crate::mux::opt("ControlPath", &path));
                v.extend(crate::mux::opt("ControlPersist", m.persist.to_string()));
                v
            }
            (false, c) if c.is_session() => NO_CONTROL_OPTS.iter().map(OsString::from).collect(),
            (false, _) => Vec::new(),
        }
    }

    /// `ssh -O <op>` against acs's master for this destination: the same
    /// socket and the same options, so it reaches the master a dial would.
    pub fn control_argv(&self, op: &str) -> Option<Vec<OsString>> {
        let path = self.control_path()?;
        let mut v = vec![self.ssh.clone()];
        v.extend(crate::mux::opt("ControlPath", &path));
        v.extend(self.opts());
        if let Some(key) = self.effective_identity() {
            v.push("-i".into());
            v.push(key.into());
        }
        v.push("-O".into());
        v.push(op.into());
        v.push("--".into());
        v.push(self.destination.clone().into());
        Some(v)
    }
}

/// Split a forward spec on the colons that separate its fields, leaving the
/// ones inside an IPv6 literal's `[…]` alone. `None`: the brackets do not
/// balance.
fn colon_fields(spec: &str) -> Option<Vec<&str>> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0u32;
    for (i, c) in spec.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.checked_sub(1)?,
            ':' if depth == 0 => {
                out.push(&spec[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    (depth == 0).then(|| {
        out.push(&spec[start..]);
        out
    })
}

/// An address field: a name or an IPv4 literal, or an IPv6 one in `[…]`.
fn addr_ok(s: &str) -> bool {
    let inner = match s.strip_prefix('[') {
        Some(rest) => match rest.strip_suffix(']') {
            Some(inner) => inner,
            None => return false,
        },
        None => s,
    };
    !inner.is_empty() && !inner.contains(['[', ']']) && !inner.contains(char::is_whitespace)
}

/// Check a `-L` spec before any ssh is spawned: ssh would only find a bad
/// one per dial, printing its own complaint onto the session's terminal
/// mid-reconnect (DESIGN §7.1).
///
/// Only the TCP forms are taken — `[bind_address:]port:host:hostport`, an
/// IPv6 literal in `[…]` — because a unix-socket forward's grammar is
/// ambiguous enough that checking it would reject specs ssh accepts.
/// `-o LocalForward=…` stays the unchecked pass-through for those.
pub fn check_local_forward(spec: &str) -> Result<(), String> {
    let bad = |why: String| {
        Err(format!(
            "bad -L '{spec}': {why} — want [bind_address:]port:host:hostport, \
             as ssh spells it (a unix socket needs -o LocalForward=… instead)"
        ))
    };
    if spec.contains('/') {
        return bad("acs does not take socket paths here".into());
    }
    let Some(fields) = colon_fields(spec) else {
        return bad("the [] around an address do not balance".into());
    };
    let (bind, port, host, hostport) = match fields[..] {
        [p, h, hp] => (None, p, h, hp),
        [b, p, h, hp] => (Some(b), p, h, hp),
        _ => {
            return bad(format!(
                "want 3 or 4 colon-separated fields, not {}",
                fields.len()
            ))
        }
    };
    // An empty bind address, like `*`, means every interface to ssh.
    if let Some(b) = bind.filter(|b| !b.is_empty() && *b != "*" && !addr_ok(b)) {
        return bad(format!("'{b}' is not a bind address"));
    }
    for (what, p) in [("port", port), ("hostport", hostport)] {
        if !matches!(p.parse::<u16>(), Ok(n) if n > 0) {
            return bad(format!("{what} '{p}' is not a number from 1 to 65535"));
        }
    }
    if !addr_ok(host) {
        return bad(format!("'{host}' is not a host"));
    }
    Ok(())
}

/// The command line a remote command's words make, as ssh makes it: joined
/// with single spaces, for the remote login shell to read — so quoting
/// meant for the remote must survive the local shell, exactly as with
/// `ssh host 'a | b'` (DESIGN §4.2, §7.5).
pub fn command_line(words: &[String]) -> String {
    words.join(" ")
}

/// Quote a string for POSIX `sh`: as it is when every byte is one the
/// shell takes literally, otherwise [`sh_single_quote`]d.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:@,+%".contains(&b))
    {
        return s.to_string();
    }
    sh_single_quote(s)
}

/// `s` as one POSIX shell word, always in single quotes, with an embedded
/// quote written the only way a single-quoted string can hold one.
///
/// Inside single quotes `sh` expands nothing at all — no `$`, no backtick,
/// no `\`, and a newline is a newline rather than the end of a command — so
/// this is total: whatever `s` is becomes exactly that string. For a value
/// whose shape a reader relies on (`cargo xtask package` writes
/// `name='…'` lines that are read back), where [`sh_quote`] would leave a
/// plain word bare.
#[inline(always)] // out of line, a wrapper costs the slim build an unwind entry
pub fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod quote_tests {
    use super::*;

    /// acs-sseq: `cargo xtask package` writes `name='…'` and reads it
    /// back, so it needs the quotes even on a plain word that [`sh_quote`]
    /// would leave bare; both escape a quote the same way.
    #[test]
    fn single_quoting_always_quotes() {
        let url = "https://github.com/michel-onstein/acs/releases";
        assert_eq!(sh_quote(url), url);
        assert_eq!(sh_single_quote(url), format!("'{url}'"));
        assert_eq!(sh_single_quote(""), "''");
        assert_eq!(sh_single_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("it's"), sh_single_quote("it's"));
    }
}

/// Where the remote side looks for the binary of exactly `version`.
///
/// The version is quoted like every other value that reaches the remote
/// shell (acs-ciz). It sits inside double quotes in [`prelude`], where `$`,
/// a backtick and a backslash are all still live, so an unquoted one would
/// be command execution for any caller that ever passed something other
/// than the compile-time constant — and nothing in the signature says it
/// may not.
pub fn remote_candidates(version: &str) -> [String; 2] {
    let v = sh_quote(version);
    [
        // `$HOME` is quoted on its own so a home with a space still works,
        // and the rest is already shell-safe, so the caller must not wrap
        // these in quotes again — that would make the quoting literal.
        format!(
            concat!("\"$HOME\"/", crate::layout::user_root_str!(), "/{}/acs"),
            v
        ),
        format!(concat!(crate::layout::system_root_str!(), "/{}/acs"), v),
    ]
}

/// The POSIX sh script run on the remote: exec our own version of acs with
/// `args`, or report what is missing with an `ACS-NEED` line.
pub fn prelude(version: &str, args: &[&str]) -> String {
    prelude_with(version, args, None)
}

/// [`prelude`] that, after `ACS-NEED`, waits on the same connection for the
/// client to install acs (acs-6k2, DESIGN §8.1): first contact is then one
/// ssh handshake rather than four.
///
/// It reads stdin a line at a time — the `read` builtin takes one byte at a
/// time from a pipe, so nothing past the line is consumed — and passes over
/// everything until the line `ACS-INSTALL <sync>`. That skips the HELLO the
/// client sent ahead with the dial (acs-trw), which was meant for a proxy
/// that turned out not to be there. `sync` is random per dial, so no HELLO
/// can hold it by chance. The line after it is the install script
/// ([`crate::install`]), which reads exactly the bytes it was told to from
/// the same stdin, checks them **before** anything is made executable, and
/// installs. Then the candidates are tried again with every check above —
/// owner, mode, every directory on the way — and the new binary is exec'd
/// on the stdin that is left, which starts with the client's next HELLO.
///
/// The script arrives on stdin rather than in this command line because it
/// carries digests and lengths the client only knows once `ACS-NEED` has
/// said which target to send. It is no more trusted than the command line:
/// both come from the client, over the one authenticated channel.
///
/// The exit statuses: the script's own (3 no gzip, 4 nothing to hash with,
/// 5 a checksum mismatch, anything else a failed step), or
/// [`INSTALLED_BUT_REFUSED`] when the install went through and the prelude
/// still would not run what it put there. End of input before the sync
/// line — the client chose not to install — exits quietly.
pub fn prelude_installing(version: &str, args: &[&str], sync: &str) -> String {
    prelude_with(version, args, Some(sync))
}

/// The prelude's exit status when it installed acs and then refused to run
/// it (a directory on the way that someone else can write, say).
pub const INSTALLED_BUT_REFUSED: i32 = 6;

fn prelude_with(version: &str, args: &[&str], sync: Option<&str>) -> String {
    let args: Vec<String> = args.iter().map(|a| sh_quote(a)).collect();
    let [home, system] = remote_candidates(version);
    // Before exec'ing anything, check it is ours or root's and that nobody
    // else can write it or the directory holding it (acs-08m). The path is
    // fixed and acs runs it on every connection, so on a host where `$HOME` or
    // `~/.local/share` is group-writable — umask 002 with a shared group,
    // which lab and appliance images still ship — another local user plants
    // a binary there once and owns every later session.
    //
    // `ls -ldn` rather than `test -O`, which is not POSIX and is missing
    // from dash: field 1 is the mode string, where character 6 is group
    // write and character 9 is other write, and field 3 is the numeric
    // owner. `-L` so the mode and owner read are the *target's* when the
    // candidate is a symlink (acs-gov): without it the link's own mode was
    // read, which is `lrwxrwxrwx` on Linux — matching the pattern, so a
    // symlinked binary was always refused, and for a reason that was not
    // true — and `lrwxr-xr-x` on macOS, where it passed and the target was
    // never looked at at all.
    //
    // Following the link answers what is executed, not who can change what
    // is executed, so `acs_safe` walks the chain itself with `readlink` and
    // demands that **every directory it passes through** — the one holding
    // each link, and the one holding the final file — passes the ownership
    // and mode test below, as does the final file itself. A link's own mode
    // is never judged: it cannot be set meaningfully, and write access to
    // the directory, not to the link, is what lets someone repoint it.
    //
    // `readlink` is not in POSIX.1-2017 (it arrived in 2024) but is in
    // busybox, toybox, coreutils and the BSDs. It is consulted only for a
    // candidate that *is* a symlink — which no acs install produces — and a
    // host without it refuses that candidate and falls back to installing a
    // real file, so the common path keeps the dependencies it always had.
    //
    // A refusal says "writable by others" and shows the mode, rather than
    // naming the group and other bits it tested: `-v` echoes this whole
    // script into the client's terminal, and several tests wait for the two
    // letters "up" to mean their program has started — which the word
    // "group" would satisfy from the echo, before any connection exists.
    // The mode string is the better half of the message anyway; it says
    // which bit is set without the reader taking the shell's word for it.
    //
    // **Owned by you *or* by root** (acs-6w9). acs-08m wrote "owned by the
    // invoking user", which made the second candidate — DESIGN §8's
    // `/usr/local/lib/acs/<version>/acs`, "an optional system-wide location
    // an administrator can populate once for all users" — refusable by
    // construction: an administrator populates it as root, so every
    // non-root user refused it and fell through to a per-user install. Root
    // already owns the machine, the sshd that authenticated this session
    // and every binary on `PATH`; a file root owns that neither group nor
    // other can write, in directories root owns that neither group nor
    // other can write, is not a weaker guarantee than one of the user's
    // own. What the widening must not do is accept a root-owned file
    // somebody else can *substitute*, and it does not: the directory
    // holding it is checked by the same rule, so a root-owned file in a
    // world- or group-writable directory is still refused, as is one owned
    // by any third uid.
    //
    // The rule is the same for both candidates rather than root-only for
    // the system one. It is one sentence to state and one condition to
    // read; making it depend on which path is being checked would mean
    // threading that through `acs_ok`, in a script whose every byte is
    // echoed by `-v` and crosses the wire on every connection. And the
    // narrow version buys nothing: for root to have placed a file under
    // someone's `$HOME`, root already had the power that accepting it
    // grants, while refusing it breaks the appliance images that bake a
    // per-user install into a root-owned tree.
    //
    // `[ -f ]` as well as `[ -x ]` (acs-6w9): `[ -x ]` is true of a
    // *directory*, so a directory at a candidate path was `exec`'d, `sh`
    // exited 126, and the loop's closing `printf` never ran — the client
    // saw a silent failure instead of a request to install. A path that is
    // not a regular file is now simply not there, which is how a dangling
    // link is already treated.
    //
    // Every variable is `acs_`-prefixed (acs-6w9). `u`, `b`, `p`, `n`, `t`
    // and `w` are ordinary enough names that one of them being *exported*
    // in the ssh environment is not far-fetched, and the prelude would have
    // handed the changed value to the acs it execs and to the user's remote
    // shell. The function names were already prefixed.
    format!(
        "acs_u=$(id -u); acs_w=; \
         acs_ok() {{ \
         set -- \"$1\" $(ls -ldnL \"$1\" 2>/dev/null); \
         [ -n \"$2\" ] || {{ acs_w=\"cannot read $1\"; return 1; }}; \
         case \"$2\" in \
         ?????w*|????????w*) acs_w=\"$1 is writable by others: $2\"; return 1;; \
         l*) acs_w=\"$1 is a symlink that does not resolve\"; return 1;; \
         esac; \
         [ \"$4\" = \"$acs_u\" ] || [ \"$4\" = 0 ] || \
         {{ acs_w=\"$1 is owned by uid $4, not by you or root\"; return 1; }}; }}; \
         acs_safe() {{ \
         [ -e \"$1\" ] || {{ acs_w=\"$1 does not exist\"; return 1; }}; \
         acs_p=$1; acs_n=0; \
         while [ -L \"$acs_p\" ]; do \
         acs_n=$((acs_n+1)); \
         [ \"$acs_n\" -le 16 ] || \
         {{ acs_w=\"$1 leads through more than 16 symlinks\"; return 1; }}; \
         acs_ok \"$(dirname \"$acs_p\")\" || return 1; \
         acs_t=$(readlink \"$acs_p\" 2>/dev/null); \
         [ -n \"$acs_t\" ] || {{ acs_w=\"cannot resolve the symlink $acs_p\"; return 1; }}; \
         case \"$acs_t\" in /*) acs_p=$acs_t;; *) acs_p=$(dirname \"$acs_p\")/$acs_t;; esac; \
         done; \
         acs_ok \"$acs_p\" && acs_ok \"$(dirname \"$acs_p\")\"; }}; \
         acs_run() {{ \
         for acs_b in {home} {system}; do \
         if [ -f \"$acs_b\" ] && [ -x \"$acs_b\" ]; then \
         if acs_safe \"$acs_b\"; then exec \"$acs_b\" {args}; fi; \
         printf 'acs: refusing to run %s: %s\\n' \"$acs_b\" \"$acs_w\" >&2; \
         fi; \
         done; }}; \
         acs_run; \
         printf '\\nACS-NEED %s %s\\n' \"$(uname -s)\" \"$(uname -m)\"{tail}",
        args = args.join(" "),
        tail = sync.map(install_tail).unwrap_or_default(),
    )
}

/// What [`prelude_installing`] adds after `ACS-NEED`. `(eval …); s=$?`
/// rather than `(eval …) || exit`: on the left of `||`, `set -e` inside the
/// script would be ignored, and it is what stops the script at the first
/// failed step.
fn install_tail(sync: &str) -> String {
    format!(
        "; while IFS= read -r acs_l; do \
         case $acs_l in *{line}) \
         IFS= read -r acs_l || exit 1; \
         (eval \"$acs_l\"); acs_s=$?; \
         [ \"$acs_s\" = 0 ] || exit \"$acs_s\"; \
         acs_run; \
         echo 'acs: the new install cannot be run' >&2; \
         exit {refused};; \
         esac; done",
        line = sh_quote(&format!("{} {sync}", crate::proto::INSTALL_MARKER)),
        refused = INSTALLED_BUT_REFUSED,
    )
}

/// The command string handed to ssh. The remote login shell may be fish or
/// tcsh, so the script runs under `sh -c` and is passed as one quoted word.
pub fn remote_command(script: &str) -> String {
    format!("sh -c {}", sh_quote(script))
}

/// Convenience: the full remote command to run `acs <args>` of `version`.
pub fn remote_acs(version: &str, args: &[&str]) -> String {
    remote_command(&prelude(version, args))
}

/// [`remote_acs`] with [`prelude_installing`].
pub fn remote_acs_installing(version: &str, args: &[&str], sync: &str) -> String {
    remote_command(&prelude_installing(version, args, sync))
}

/// Render argv for `-v` diagnostics.
pub fn display_argv(argv: &[OsString]) -> String {
    argv.iter()
        .map(|a| sh_quote(&OsStr::to_string_lossy(a)))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::os::unix::fs::PermissionsExt;

    fn t() -> Transport {
        Transport {
            ssh: "ssh".into(),
            user_opts: [
                "-i",
                "~/.ssh/id_work",
                "-o",
                "ControlMaster=auto",
                "-p",
                "2222",
            ]
            .iter()
            .map(OsString::from)
            .collect(),
            destination: "me@box".into(),
            identity_file: None,
            local_forwards: Vec::new(),
            transport_cmd: None,
            mux: None,
            route: None,
            knock: None,
            jump: None,
        }
    }

    /// The same transport with acs's master at a fixed path, so the
    /// options it adds can be spelled out.
    fn muxed() -> Transport {
        let mut t = t();
        t.mux = Some(crate::mux::Mux {
            dir: "/tmp/acs-mux-test".into(),
            persist: 300,
        });
        t
    }

    fn strs(v: Vec<OsString>) -> Vec<String> {
        v.into_iter().map(|s| s.into_string().unwrap()).collect()
    }

    #[test]
    fn session_call_puts_transport_options_first() {
        assert_eq!(
            strs(t().argv(Call::Session, "REMOTE")),
            [
                "ssh",
                "-T",
                "-e",
                "none",
                "-o",
                "ServerAliveInterval=0",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-i",
                "~/.ssh/id_work",
                "-o",
                "ControlMaster=auto",
                "-p",
                "2222",
                "--",
                "me@box",
                "REMOTE"
            ]
        );
    }

    /// acs-9n3: the first connection may join or start the master acs owns
    /// — its own socket, its own persist window, ahead of the user's
    /// options so a `-o ControlPath` of theirs cannot point it elsewhere.
    #[test]
    fn a_first_connection_and_a_side_call_share_acss_own_master() {
        let tr = muxed();
        let path = tr.control_path().unwrap();
        let path = path.to_str().unwrap();
        for call in [Call::Session, Call::Side] {
            let v = strs(tr.argv(call, "R"));
            let at = v.iter().position(|a| a == "ControlMaster=auto").unwrap();
            assert_eq!(
                v[at - 1..at + 5],
                [
                    "-o",
                    "ControlMaster=auto",
                    "-o",
                    &format!("ControlPath={path}"),
                    "-o",
                    "ControlPersist=300"
                ],
                "{call:?}: {v:?}"
            );
            // Ours win: ssh keeps the first value it sees (DESIGN §7.1),
            // and the user's own `-o ControlMaster=auto` comes later.
            assert!(
                at < v.iter().position(|a| a == "-p").unwrap(),
                "{call:?}: {v:?}"
            );
            assert!(!v.iter().any(|a| a == "ControlPath=none"), "{call:?}");
        }
        // Both calls reach the same socket, or `acs list <host>` would
        // leave a master the attach then could not use.
        let of = |c| {
            strs(tr.argv(c, "R"))
                .into_iter()
                .find(|a| a.starts_with("ControlPath="))
        };
        assert_eq!(of(Call::Session), of(Call::Side));
    }

    /// acs-9n3: the hazard §3 opted out of belongs to the redial, and the
    /// redial still opts out — whatever master is up, and whether or not
    /// this client is the one that started it.
    #[test]
    fn a_redial_never_multiplexes() {
        for tr in [t(), muxed()] {
            let v = strs(tr.argv(Call::Redial, "R"));
            assert!(v.contains(&"ControlMaster=no".to_string()), "{v:?}");
            assert!(v.contains(&"ControlPath=none".to_string()), "{v:?}");
            assert!(!v.iter().any(|a| a.starts_with("ControlPersist")), "{v:?}");
            // Nothing else about it differs from the first connection's.
            let first: Vec<String> = strs(t().argv(Call::Session, "R"));
            assert_eq!(v, first, "{v:?}");
        }
    }

    /// `acs list` asks every alias at once (DESIGN §7.3): starting a master
    /// on each would leave a dozen authenticated connections behind a
    /// listing, and several `ControlMaster=auto` racing for one host wedge
    /// each other. Joining one has neither problem (acs-hmv): the batch
    /// names acs's socket with `ControlMaster=no`, ahead of the user's
    /// options, and nothing that would start or keep a master.
    #[test]
    fn a_batch_call_joins_the_master_and_never_starts_one() {
        let tr = muxed();
        let path = tr.control_path().unwrap();
        let v = strs(tr.argv(Call::Batch, "R"));
        assert_eq!(
            v[..12],
            [
                "ssh",
                "-T",
                "-e",
                "none",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ControlMaster=no",
                "-o",
                &format!("ControlPath={}", path.to_str().unwrap()),
            ],
            "{v:?}"
        );
        assert!(!v.iter().any(|a| a.starts_with("ControlPersist")), "{v:?}");
        // The user's own `-o ControlMaster=auto` comes after, so it loses.
        assert_eq!(v.iter().filter(|a| *a == "ControlMaster=auto").count(), 1);
        assert!(v.iter().position(|a| a == "ControlMaster=auto").unwrap() > 12);
        // The same socket the session and side calls use.
        assert!(strs(tr.argv(Call::Side, "R")).contains(&v[11]));
        assert!(tr.multiplexes(Call::Batch));
        assert!(!tr.multiplexes(Call::Redial));
        // With no master, the user's own multiplexing is still theirs.
        let v = strs(t().argv(Call::Batch, "R"));
        assert!(!v.iter().any(|a| a.starts_with("ControlPath=")), "{v:?}");
        assert!(!v.iter().any(|a| a == "ControlMaster=no"), "{v:?}");
    }

    /// `ssh -O check` / `-O exit` must reach the socket a dial would, with
    /// the same key and options, or it would answer about another master.
    #[test]
    fn the_control_command_names_the_same_socket_as_a_dial() {
        let mut tr = muxed();
        tr.identity_file = Some("/keys/devbox".into());
        tr.user_opts = vec!["-p".into(), "2222".into()];
        let path = tr.control_path().unwrap();
        assert_eq!(
            strs(tr.control_argv("exit").unwrap()),
            [
                "ssh",
                "-o",
                &format!("ControlPath={}", path.to_str().unwrap()),
                "-p",
                "2222",
                "-i",
                "/keys/devbox",
                "-O",
                "exit",
                "--",
                "me@box"
            ]
        );
        assert!(strs(tr.argv(Call::Session, "R"))
            .contains(&format!("ControlPath={}", path.to_str().unwrap())));
        // Nothing to talk to without a master.
        assert!(t().control_argv("exit").is_none());
    }

    /// acs-s9hl: an alias's `tunnel_via` dials through `-J`, on every
    /// kind of call, after the user's options — unless those name a proxy
    /// of their own, which wins (ssh refuses a second `-J`). The master's
    /// socket is a different one with the jump than without.
    #[test]
    fn a_tunnel_via_jump_is_passed_as_dash_j_unless_the_user_names_a_proxy() {
        let mut tr = t();
        tr.jump = Some("gate@goratschin.lan,fellmer.local".into());
        for call in [Call::Session, Call::Redial, Call::Side, Call::Batch] {
            let v = strs(tr.argv(call, "R"));
            let j = v.iter().position(|a| a == "-J").expect("a -J");
            assert_eq!(v[j + 1], "gate@goratschin.lan,fellmer.local");
            assert!(j > v.iter().position(|a| a == "2222").unwrap(), "{v:?}");
        }
        assert_eq!(tr.opts().len(), tr.user_opts.len() + 2);
        let direct = Transport {
            jump: None,
            ..muxed()
        };
        let jumped = Transport {
            jump: tr.jump.clone(),
            ..muxed()
        };
        assert_ne!(direct.control_path(), jumped.control_path());
        for opts in [
            ["-J", "mine"],
            ["-o", "ProxyJump=mine"],
            ["-o", "proxycommand nc %h %p"],
        ] {
            let mut tr = tr.clone();
            tr.user_opts = opts.iter().map(OsString::from).collect();
            assert!(tr.user_proxy());
            let v = strs(tr.argv(Call::Session, "R"));
            assert_eq!(
                v.iter().filter(|a| *a == "-J").count(),
                opts[0].eq("-J") as usize
            );
            assert!(!v.iter().any(|a| a.contains("goratschin")), "{v:?}");
        }
    }

    #[test]
    fn side_call_keeps_the_users_multiplexing() {
        let v = strs(t().argv(Call::Side, "R"));
        assert_eq!(v[..4], ["ssh", "-T", "-e", "none"]);
        assert!(!v.iter().any(|a| a == "ControlMaster=no"));
        assert_eq!(
            v[4..],
            [
                "-i",
                "~/.ssh/id_work",
                "-o",
                "ControlMaster=auto",
                "-p",
                "2222",
                "--",
                "me@box",
                "R"
            ]
        );
    }

    #[test]
    fn batch_call_never_prompts_and_gives_up_on_a_dead_host() {
        let v = strs(t().argv(Call::Batch, "R"));
        assert_eq!(
            v[..8],
            [
                "ssh",
                "-T",
                "-e",
                "none",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10"
            ]
        );
        // The user's options follow, multiplexing included.
        assert_eq!(v[8..], strs(t().argv(Call::Side, "R"))[4..]);
    }

    #[test]
    fn a_configured_key_goes_to_ssh_unless_the_command_line_names_one() {
        let mut tr = t();
        tr.identity_file = Some("/keys/devbox".into());
        // The user's -i wins: ssh would otherwise try both.
        let v = strs(tr.argv(Call::Session, "R"));
        assert_eq!(v.iter().filter(|a| *a == "-i").count(), 1, "{v:?}");
        assert!(!v.iter().any(|a| a == "/keys/devbox"), "{v:?}");

        tr.user_opts = ["-p", "2222", "-o", "IdentitiesOnly=yes"]
            .iter()
            .map(OsString::from)
            .collect();
        for call in [Call::Session, Call::Side, Call::Batch] {
            let v = strs(tr.argv(call, "R"));
            let n = v.len();
            assert_eq!(
                v[n - 9..],
                [
                    "-p",
                    "2222",
                    "-o",
                    "IdentitiesOnly=yes",
                    "-i",
                    "/keys/devbox",
                    "--",
                    "me@box",
                    "R"
                ],
                "{call:?}"
            );
        }

        // -o IdentityFile, in any spelling ssh takes, names a key too.
        for o in [
            "IdentityFile=~/.ssh/k",
            "identityfile ~/.ssh/k",
            " IDENTITYFILE=k",
        ] {
            tr.user_opts = vec!["-o".into(), o.into()];
            assert!(tr.user_identity(), "{o}");
            let v = strs(tr.argv(Call::Session, "R"));
            assert!(!v.iter().any(|a| a == "-i"), "{o}: {v:?}");
        }
        tr.user_opts = vec!["-o".into(), "IdentitiesOnly=yes".into()];
        assert!(!tr.user_identity());
        // A value that only looks like the flag is not one.
        tr.user_opts = vec!["-J".into(), "-i".into()];
        assert!(!tr.user_identity());
    }

    /// acs-6f5: a forward belongs to the user's session. The side and batch
    /// calls are ssh processes of their own — `acs list`, the remote
    /// install, the session menu over every alias — and a `-L` on those
    /// would have several of them binding the same local port at once.
    #[test]
    fn a_local_forward_goes_to_the_session_ssh_and_no_other_call() {
        let mut tr = t();
        tr.local_forwards = vec!["8080:localhost:80".into(), "5432:db:5432".into()];
        let v = strs(tr.argv(Call::Session, "R"));
        let n = v.len();
        assert_eq!(
            v[n - 7..],
            [
                "-L",
                "8080:localhost:80",
                "-L",
                "5432:db:5432",
                "--",
                "me@box",
                "R"
            ],
            "{v:?}"
        );
        // After the user's options, so an -o of theirs still wins (§7.1).
        assert!(
            v.iter().position(|a| a == "-L") > v.iter().position(|a| a == "-p"),
            "{v:?}"
        );
        for call in [Call::Side, Call::Batch] {
            let v = strs(tr.argv(call, "R"));
            assert!(!v.iter().any(|a| a == "-L"), "{call:?}: {v:?}");
            assert!(!v.iter().any(|a| a.contains("8080")), "{call:?}: {v:?}");
            // Nothing else about those calls changed.
            assert_eq!(v, strs(t().argv(call, "R")), "{call:?}");
        }
        // The redial is the same session, so it rebinds the same forward
        // (DESIGN §7.1: the listener dies with the ssh child).
        assert_eq!(
            strs(tr.argv(Call::Redial, "R")),
            strs(tr.argv(Call::Session, "R"))
        );
    }

    #[test]
    fn a_configured_key_still_follows_the_forwards() {
        let mut tr = t();
        tr.local_forwards = vec!["8080:localhost:80".into()];
        tr.identity_file = Some("/keys/devbox".into());
        tr.user_opts = vec!["-p".into(), "2222".into()];
        assert_eq!(
            strs(tr.argv(Call::Session, "R")),
            [
                "ssh",
                "-T",
                "-e",
                "none",
                "-o",
                "ServerAliveInterval=0",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-p",
                "2222",
                "-L",
                "8080:localhost:80",
                "-i",
                "/keys/devbox",
                "--",
                "me@box",
                "R"
            ]
        );
    }

    #[test]
    fn a_local_forward_spec_is_checked_before_any_ssh_runs() {
        for good in [
            "8080:localhost:80",
            "127.0.0.1:8080:db.internal:5432",
            ":8080:h:80",
            "*:8080:h:80",
            "8080:[::1]:80",
            "[::1]:8080:[fe80::1%eth0]:80",
            "65535:h:1",
        ] {
            assert_eq!(check_local_forward(good), Ok(()), "{good}");
        }
        let cases = [
            ("", "want 3 or 4"),
            ("8080", "want 3 or 4"),
            ("8080:localhost", "want 3 or 4"),
            ("8080:localhost:80:9:9", "want 3 or 4"),
            ("http:localhost:80", "port 'http' is not a number"),
            ("0:localhost:80", "port '0' is not a number"),
            ("99999:localhost:80", "port '99999' is not a number"),
            ("8080:localhost:www", "hostport 'www' is not a number"),
            ("8080:localhost:0", "hostport '0' is not a number"),
            ("8080::80", "'' is not a host"),
            ("1.2.3.4:8080::80", "'' is not a host"),
            ("nope:8080:h:80/x", "socket paths"),
            ("/tmp/s:localhost:80", "socket paths"),
            ("[::1:8080:h:80", "do not balance"),
            ("]:8080:h:80", "do not balance"),
            ("[a][b]:8080:h:80", "is not a bind address"),
            ("8080:host name:80", "is not a host"),
        ];
        for (bad, want) in cases {
            let e = check_local_forward(bad).unwrap_err();
            assert!(e.contains(want), "{bad:?}: {e}");
            // Every complaint says what a spec should look like.
            assert!(e.contains("port:host:hostport"), "{bad:?}: {e}");
        }
    }

    /// acs-7sti: a session dial through a proxy goes without
    /// `ConnectTimeout`, which would cover the jump host's password prompt;
    /// every other option is the same, and a batch call keeps its own.
    #[test]
    fn a_proxied_session_call_has_no_connect_timeout() {
        let mut tr = t();
        tr.route = Some(Route {
            proxied: true,
            ..Route::default()
        });
        for call in [Call::Session, Call::Redial] {
            let direct = strs(t().argv(call, "R"));
            let mut want = direct.clone();
            let at = want.iter().position(|a| a == "ConnectTimeout=10").unwrap();
            want.drain(at - 1..=at);
            assert_eq!(strs(tr.argv(call, "R")), want);
        }
        let batch = strs(tr.argv(Call::Batch, "R"));
        assert!(
            batch.contains(&"ConnectTimeout=10".to_string()),
            "{batch:?}"
        );
    }

    /// acs-7sti: `ssh -G`, given the user's options, decides — so a `-J`
    /// on the command line and a `ProxyCommand` in ssh_config both count,
    /// `none` does not, and an ssh that cannot answer leaves the timeout.
    #[test]
    fn ssh_dash_g_says_whether_a_dial_goes_through_a_proxy() {
        let dir = TempDir::new();
        let fake = dir.path().join("ssh");
        std::fs::write(
            &fake,
            "#!/bin/sh\n[ \"$1\" = -G ] || exit 2\n\
             for d; do :; done\n\
             case \" $* \" in *' -J '*) echo 'proxyjump bastion'; exit 0 ;; esac\n\
             case \"$d\" in\n\
             cfg) echo 'proxycommand nc -X connect %h %p' ;;\n\
             broken) exit 255 ;;\n\
             *) printf 'proxyjump none\\nproxycommand none\\n' ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tr = |dest: &str, opts: &[&str]| Transport {
            ssh: fake.clone().into(),
            user_opts: opts.iter().map(OsString::from).collect(),
            ..Transport::new(dest)
        };
        let proxied = |t: Transport| t.route().is_some_and(|r| r.proxied);
        assert!(proxied(tr("box", &["-J", "me@bastion"])));
        assert!(proxied(tr("cfg", &[])));
        assert!(!proxied(tr("box", &[])));
        assert_eq!(tr("broken", &[]).route(), None);
        // A session dial learns it; a batch call and the test transport
        // never ask.
        assert!(tr("cfg", &[]).for_dial(Call::Redial, false).proxied());
        assert!(!tr("cfg", &[]).for_dial(Call::Batch, false).proxied());
        assert_eq!(tr("cfg", &[]).for_dial(Call::Batch, false).route, None);
        let mut cmd = tr("cfg", &[]);
        cmd.transport_cmd = Some("sh -c".into());
        assert!(!cmd.for_dial(Call::Session, false).proxied());
        // A dial that knocks asks whatever the call, the test transport
        // included: the knock goes where ssh connects (KNOCK_DESIGN §3.2).
        assert!(tr("cfg", &[]).for_dial(Call::Batch, true).proxied());
        assert!(tr("cfg", &[]).for_dial(Call::Side, true).proxied());
        assert!(cmd.for_dial(Call::Session, true).proxied());
        // An ssh -G that fails leaves the dial unproxied, so the connect
        // timeout stays as it always did.
        let broken = tr("broken", &[]).for_dial(Call::Session, false);
        assert_eq!(broken.route, None);
        assert!(strs(broken.argv(Call::Session, "R")).contains(&"ConnectTimeout=10".to_string()));
    }

    /// KNOCK_DESIGN §3.2: each field `Route` reads from `ssh -G`.
    #[test]
    fn route_reads_each_field_from_ssh_dash_g() {
        let out = "user me\nhostname 10.0.0.7\nport 2222\naddressfamily inet6\n\
                   bindaddress 192.0.2.1\nbindinterface eth1\nproxyjump none\nproxycommand none\n";
        assert_eq!(
            Route::parse(out),
            Route {
                hostname: Some("10.0.0.7".into()),
                port: Some(2222),
                addressfamily: AddressFamily::Inet6,
                bindaddress: Some("192.0.2.1".into()),
                bindinterface: Some("eth1".into()),
                proxied: false,
                proxy: None,
            }
        );
        for (v, want) in [
            ("any", AddressFamily::Any),
            ("inet", AddressFamily::Inet),
            ("inet6", AddressFamily::Inet6),
        ] {
            let r = Route::parse(&format!("addressfamily {v}\n"));
            assert_eq!(r.addressfamily, want, "{v}");
        }
        // ssh -G names no bindaddress unless one is set.
        let none = Route::parse("hostname h\nport 22\n");
        assert_eq!((none.bindaddress, none.bindinterface), (None, None));
        // A port that is not one is no port.
        assert_eq!(Route::parse("port many\n").port, None);
        assert_eq!(Route::parse(""), Route::default());
    }

    /// acs-7sti: a `proxyjump` or `proxycommand` other than `none` is a
    /// proxied route, and the host and port are still read beside it.
    #[test]
    fn route_is_proxied_by_proxyjump_or_proxycommand() {
        for line in ["proxyjump bastion", "proxycommand nc -X connect %h %p"] {
            let r = Route::parse(&format!("hostname h\nport 22\n{line}\n"));
            assert!(r.proxied, "{line}");
            assert_eq!((r.hostname.as_deref(), r.port), (Some("h"), Some(22)));
        }
        assert!(!Route::parse("proxyjump none\nproxycommand none\n").proxied);
        // Messages name the proxy (KNOCK_DESIGN §5); a jump host over a
        // command, whichever ssh -G prints first.
        let proxy = |out: &str| Route::parse(out).proxy;
        assert_eq!(
            proxy("proxyjump me@bastion\n").as_deref(),
            Some("ProxyJump me@bastion")
        );
        assert_eq!(
            proxy("proxycommand nc %h %p\n").as_deref(),
            Some("a ProxyCommand")
        );
        assert_eq!(
            proxy("proxycommand nc %h %p\nproxyjump b\n").as_deref(),
            Some("ProxyJump b")
        );
        assert_eq!(proxy("proxyjump none\n"), None);
    }

    /// `Route::read` gives `None` for an ssh -G that fails, exits non-zero
    /// or outlasts its deadline, and the route for one that answers.
    ///
    /// acs-undu: only the slow call has a tight deadline. Under the whole
    /// suite's load the first exec of the freshly written fake took over
    /// 700 ms on macOS, so a shared 500 ms deadline failed the answering
    /// call; the calls that answer get one they never come near.
    #[test]
    fn route_read_fails_on_a_failing_or_slow_ssh_dash_g() {
        let dir = TempDir::new();
        let fake = dir.path().join("ssh");
        std::fs::write(
            &fake,
            "#!/bin/sh\nfor d; do :; done\n\
             case \"$d\" in\n\
             slow) sleep 30 ;;\n\
             broken) echo 'hostname h'; exit 255 ;;\n\
             *) printf 'hostname %s\\nport 22\\n' \"$d\" ;;\n\
             esac\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let read = |dest: &str, deadline| Route::read(fake.as_os_str(), &[], dest, deadline);
        let ample = std::time::Duration::from_secs(20);
        let ok = read("box", ample).expect("an answering ssh -G");
        assert_eq!((ok.hostname.as_deref(), ok.port), (Some("box"), Some(22)));
        assert_eq!(read("broken", ample), None);
        // Killed at its deadline, far short of the 30 s it sleeps.
        let start = std::time::Instant::now();
        assert_eq!(read("slow", std::time::Duration::from_millis(500)), None);
        assert!(start.elapsed() < std::time::Duration::from_secs(10));
        let missing = dir.path().join("no-such-ssh");
        assert_eq!(
            Route::read(
                missing.as_os_str(),
                &[],
                "box",
                std::time::Duration::from_secs(1)
            ),
            None
        );
    }

    #[test]
    fn transport_cmd_replaces_ssh() {
        let mut tr = t();
        tr.transport_cmd = Some("sh -c".into());
        assert_eq!(
            strs(tr.argv(Call::Session, "echo hi")),
            ["sh", "-c", "echo hi"]
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("main"), "main");
        assert_eq!(sh_quote(""), "''");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
        assert_eq!(sh_quote("$(rm -rf ~)"), "'$(rm -rf ~)'");
    }

    fn run_sh(script: &str, home: &std::path::Path) -> String {
        let out = Command::new("sh")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    /// acs-08m: the prelude execs a fixed path on every connection. On a
    /// host where `$HOME` or `~/.local/share` is group-writable — umask 002
    /// with a shared group, which lab and appliance images still ship —
    /// another local user plants a binary there once and owns every later
    /// session. So it is checked before it is run.
    #[test]
    fn a_binary_others_could_have_written_is_not_run() {
        let home = TempDir::new();
        let dir = home.path().join(".local/share/acs/9.9.9");
        std::fs::create_dir_all(&dir).unwrap();
        let acs = dir.join("acs");
        std::fs::write(&acs, "#!/bin/sh\necho RAN\n").unwrap();

        let run = || {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(prelude("9.9.9", &["--version"]))
                .env("HOME", home.path())
                .output()
                .unwrap();
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };

        // Ours, and private: it runs.
        std::fs::set_permissions(&acs, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (out, _) = run();
        assert!(out.contains("RAN"), "an honest binary was not run: {out}");

        // Writable by the group: refused, and said so.
        std::fs::set_permissions(&acs, std::fs::Permissions::from_mode(0o775)).unwrap();
        let (out, err) = run();
        assert!(!out.contains("RAN"), "a group-writable binary was run");
        assert!(out.contains("ACS-NEED"), "no marker after refusing: {out}");
        assert!(err.contains("refusing to run"), "no reason given: {err}");
        // The refusal names the path it is talking about and why (acs-gov).
        assert!(
            err.contains(acs.to_str().unwrap()) && err.contains("is writable by others"),
            "the refusal does not name the real reason: {err}"
        );

        // Writable by anyone: refused.
        std::fs::set_permissions(&acs, std::fs::Permissions::from_mode(0o707)).unwrap();
        assert!(!run().0.contains("RAN"), "a world-writable binary was run");

        // The binary is fine, but its directory is not.
        std::fs::set_permissions(&acs, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let (out, err) = run();
        assert!(
            !out.contains("RAN"),
            "a binary in a shared directory was run"
        );
        assert!(err.contains("refusing to run"), "{err}");

        // Put it back so the temporary directory can be removed.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// acs-gov: the check above read the candidate's mode with `ls -ldn`,
    /// without `-L`, so on a symlink it judged the *link*. A link's own mode
    /// is `lrwxrwxrwx` on Linux — it matched the other-writable pattern, so
    /// every symlinked binary was refused, for a reason that was not true —
    /// and `lrwxr-xr-x` on macOS, where it passed and the target's mode and
    /// owner were never looked at at all. The prelude now follows the link
    /// and judges what it will actually exec, plus every directory on the
    /// way, since those are where someone else could substitute it.
    #[test]
    fn a_symlinked_binary_is_judged_by_the_file_it_points_at() {
        use std::os::unix::fs::symlink;

        let home = TempDir::new();
        let dir = home.path().join(".local/share/acs/9.9.9");
        let store = home.path().join("store");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        let mode = |p: &std::path::Path, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };
        mode(&dir, 0o755);
        mode(&store, 0o755);

        let candidate = dir.join("acs");
        let run = || {
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(prelude("9.9.9", &["--version"]))
                .env("HOME", home.path())
                .output()
                .unwrap();
            (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        let relink = |target: &std::path::Path| {
            let _ = std::fs::remove_file(&candidate);
            symlink(target, &candidate).unwrap();
        };

        let target = store.join("acs-real");
        std::fs::write(&target, "#!/bin/sh\necho RAN\n").unwrap();

        // 1. A real binary that is ours and private: run, as before.
        mode(&target, 0o755);
        std::fs::copy(&target, &candidate).unwrap();
        mode(&candidate, 0o755);
        let (out, err) = run();
        assert!(
            out.contains("RAN"),
            "a real, safe binary was not run: {err}"
        );

        // 2. A real binary anyone can write: refused, as acs-08m left it.
        mode(&candidate, 0o777);
        let (out, err) = run();
        assert!(!out.contains("RAN"), "a real, unsafe binary was run");
        assert!(err.contains("is writable by others"), "{err}");

        // 3. A symlink to a safe target: run. This is the half that was
        //    refused outright on Linux, with a message about permissions
        //    that were never the problem.
        relink(&target);
        let (out, err) = run();
        assert!(
            out.contains("RAN"),
            "a symlink to a safe binary was refused: {err}"
        );

        // 4. A symlink to a target anyone can write: refused, naming the
        //    target. This is the half macOS ran without a word.
        mode(&target, 0o777);
        let (out, err) = run();
        assert!(
            !out.contains("RAN"),
            "a symlink to an unsafe binary was run"
        );
        assert!(out.contains("ACS-NEED"), "no marker after refusing: {out}");
        assert!(
            err.contains(target.to_str().unwrap()) && err.contains("is writable by others"),
            "the refusal does not name the target: {err}"
        );
        mode(&target, 0o755);

        // 5. A safe target in a directory anyone can write: refused. The
        //    file is fine, but whoever holds the directory can replace it.
        mode(&store, 0o777);
        let (out, err) = run();
        assert!(
            !out.contains("RAN"),
            "a target in a shared directory was run"
        );
        assert!(
            err.contains(store.to_str().unwrap()) && err.contains("is writable by others"),
            "the refusal does not name the target's directory: {err}"
        );
        mode(&store, 0o755);

        // 6. The link's own directory is where someone else would repoint
        //    it, so it is checked too.
        mode(&dir, 0o777);
        let (out, err) = run();
        assert!(!out.contains("RAN"), "a link in a shared directory was run");
        assert!(
            err.contains(dir.to_str().unwrap()) && err.contains("is writable by others"),
            "the refusal does not name the link's directory: {err}"
        );
        mode(&dir, 0o755);

        // 7. A relative link, and a chain of links, resolve the same way.
        relink(std::path::Path::new("../../../../store/acs-real"));
        let (out, err) = run();
        assert!(out.contains("RAN"), "a relative link was refused: {err}");
        let hop = store.join("acs-hop");
        let _ = std::fs::remove_file(&hop);
        symlink(&target, &hop).unwrap();
        relink(&hop);
        let (out, err) = run();
        assert!(out.contains("RAN"), "a chain of links was refused: {err}");

        // 8. A dangling link is not executable, so the prelude passes over
        //    it in silence and asks to be installed.
        relink(&store.join("gone"));
        let (out, err) = run();
        assert!(!out.contains("RAN"), "a dangling link was run");
        assert!(out.contains("ACS-NEED"), "no marker: {out}");
        assert!(
            !err.contains("refusing"),
            "a dangling link was complained about: {err}"
        );
    }

    /// acs-6w9: `[ -x "$b" ]` is true for a *directory*, so a directory with
    /// mode 755 at a candidate path was `exec`'d — `sh` exits 126 and the
    /// loop's closing `printf` is never reached, so the client saw a silent
    /// failure where it should have seen a request to install. `[ -f "$b" ]`
    /// alongside makes it a path that is simply not there, which is what a
    /// dangling link already got.
    #[test]
    fn a_directory_on_a_candidate_path_asks_to_be_installed() {
        let home = TempDir::new();
        let dir = home.path().join(".local/share/acs/9.9.9/acs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(prelude("9.9.9", &["--version"]))
            .env("HOME", home.path())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            said.contains("ACS-NEED"),
            "a directory at a candidate path printed no marker: \
             status {:?}, stdout {said:?}, stderr {err:?}",
            out.status.code()
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "stdout {said:?}, stderr {err:?}"
        );
    }

    /// acs-6w9: the prelude used to work in `u`, `b`, `p`, `n`, `t` and
    /// `w`. They are ordinary enough names that one of them being
    /// *exported* into the ssh environment is not far-fetched — and the
    /// prelude would then have handed the changed value to the acs it
    /// execs, and to the user's remote shell behind it. Every one is
    /// `acs_`-prefixed now, so the environment arrives as it was sent.
    #[test]
    fn the_prelude_does_not_disturb_the_environment_it_runs_in() {
        let home = TempDir::new();
        let dir = home.path().join(".local/share/acs/9.9.9");
        std::fs::create_dir_all(&dir).unwrap();
        let acs = dir.join("acs");
        std::fs::write(
            &acs,
            "#!/bin/sh\nprintf 'u=%s b=%s p=%s n=%s t=%s w=%s\\n' \
             \"$u\" \"$b\" \"$p\" \"$n\" \"$t\" \"$w\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&acs, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(prelude("9.9.9", &["--version"]))
            .env("HOME", home.path());
        for (k, v) in [
            ("u", "mine"),
            ("b", "yours"),
            ("p", "theirs"),
            ("n", "seven"),
            ("t", "tea"),
            ("w", "wide"),
        ] {
            cmd.env(k, v);
        }
        let out = cmd.output().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "u=mine b=yours p=theirs n=seven t=tea w=wide\n",
            "the prelude changed an exported variable; stderr {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// acs-ciz: the version reaches the remote shell inside double quotes,
    /// where `$`, a backtick and a backslash are still live. Every other
    /// value there is quoted; this one was not, so any future caller
    /// passing something other than the compile-time constant would have
    /// been command execution on the remote.
    #[test]
    fn a_hostile_version_cannot_run_a_command_on_the_remote() {
        let home = TempDir::new();
        for bad in [
            "0.1.0\"; touch pwned; \"",
            "$(touch pwned)",
            "`touch pwned`",
            "0.1.0/../../../tmp",
        ] {
            let script = prelude(bad, &["--version"]);
            let out = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .env("HOME", home.path())
                .output()
                .unwrap();
            assert!(
                !home.path().join("pwned").exists(),
                "{bad:?} ran a command: {script}"
            );
            // It simply finds nothing and says so, as any other unknown
            // version would.
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(said.contains("ACS-NEED"), "{bad:?}: {said}");
        }
    }

    #[test]
    fn prelude_reports_need_when_nothing_is_installed() {
        let home = TempDir::new();
        let out = run_sh(&prelude("9.9.9-test", &["_proxy"]), home.path());
        let uname_s =
            String::from_utf8(Command::new("uname").arg("-s").output().unwrap().stdout).unwrap();
        let uname_m =
            String::from_utf8(Command::new("uname").arg("-m").output().unwrap().stdout).unwrap();
        assert_eq!(
            out,
            format!("\nACS-NEED {} {}\n", uname_s.trim(), uname_m.trim())
        );
    }

    #[test]
    fn prelude_execs_the_versioned_binary_with_args_intact() {
        let home = TempDir::new();
        let dir = home.path().join(".local/share/acs/9.9.9-test");
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("acs");
        std::fs::write(
            &fake,
            "#!/bin/sh\nfor a in \"$@\"; do printf '<%s>' \"$a\"; done\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hostile = "x'; echo pwned; '$(id)";
        let script = prelude("9.9.9-test", &["_proxy", "--session", hostile]);
        assert_eq!(
            run_sh(&script, home.path()),
            format!("<_proxy><--session><{hostile}>")
        );
        // And through the extra `sh -c` layer ssh adds.
        let remote = remote_command(&script);
        assert_eq!(
            run_sh(&remote, home.path()),
            format!("<_proxy><--session><{hostile}>")
        );
    }

    #[test]
    fn remote_command_survives_non_posix_login_shells() {
        // The whole script is a single quoted word after `sh -c`.
        let r = remote_acs("1.0.0", &["_proxy", "--list"]);
        assert!(r.starts_with("sh -c '"), "{r}");
        assert!(r.ends_with('\''), "{r}");
        assert!(!r.contains('!'), "tcsh history expansion: {r}");
    }
}
