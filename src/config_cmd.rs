//! `acs config …` (DESIGN §7.4): read and edit the configuration files from
//! the command line.
//!
//! Edits go through the YAML tree (`yaml.rs`), so a file keeps its comments
//! and the order of everything the edit did not touch; the result is parsed
//! and validated again before it replaces the file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::config::{self, Config, HostEntry};
use crate::knock::{self, Knock};
use crate::netmatch::LocalNet;
use crate::yaml::{self, Document, Node, Value};

pub const USAGE: &str = "\
usage: acs config show                 the merged configuration and where each value is from
       acs config get <key>            one setting's value
       acs config set <key> <value>    change a setting
       acs config unset <key>          remove a setting from the file
       acs config host list            every alias and its hosts
       acs config host add <alias> <host> [--user <login>] [--identity-file <key>]
                           [--no-reachability-check] [--prefer] [--persist]
                           [--local-networks <net>,<net>] [--knock <spec>]
                           [--title-prefix <text>]
                                       add a host to an alias (after its other hosts)
       acs config host remove <alias> [<host>]
                                       remove one host, or the whole alias
       acs config host set <alias> <setting> <value>
                                       one of the alias's own settings
       acs config host unset <alias> <setting>
                                       remove one of the alias's settings from the file
       acs config path                 the files acs reads

  --global      edit /etc/acs/config.yaml instead of ~/.config/acs/config.yaml
  --local-file  edit the config.local.yaml beside it instead: read after
                config.yaml, for what belongs to this machine alone

settings: install_on_remote, update_check, command_bell, redraw_on_reconnect,
          persist (true|false: keep waiting for a lost host; default false),
          reachability_timeout (how long an alias's hosts have to answer a ping:
          500ms, 0.5s, 2s; default 500ms),
          reachability_tcp (true|false: check an alias's hosts by connecting to
          their ssh port instead of pinging them; default false),
          reachability_interval (how often a lost host is pinged; default 5s),
          prefer_local_network (true|false: try an alias's hosts on a network
          this machine is on first; default false),
          local_forwards (ports every session forwards, as -L spells them:
          8080:localhost:80,5432:db:5432 — or none),
          title_prefix (put before every window title the program sets:
          '{alias}: ' or '{host}: ', placeholders as the README lists them;
          default none)
alias settings: identity_file <key> (the ssh key of its hosts that name none),
                user <login> (the login name of its hosts that name none),
                redraw_on_reconnect, persist, prefer_local_network,
                reachability_tcp (true|false, over the global setting),
                reachability_timeout, reachability_interval,
                local_forwards (over the global setting; none for no forward),
                knock (7000,8000:udp,9000, with /delay=100ms /wait=1s /host=<jump>
                after it for the timing and target; none for no knock),
                tunnel_via <alias> (reach its hosts through the host that
                alias chooses, as ssh -J; they are not pinged from here),
                title_prefix (over the global setting; none for no prefix)
host settings: --local-networks lists the networks that make a host the local
               one: it is tried first when this machine is on one of them
               (172.16.0.0/16, fd00::/48; acs config host add)
               --knock <spec> gives a host its own knock (an alias setting too)
               --title-prefix <text> gives a host its own title prefix (over
               the alias's; none for no prefix)
precedence of the ssh key: -i, then the host's identity_file, then the alias's
precedence of the login name: user@host, then the host's user, then the alias's";

/// The top-level setting `key`, which `get`/`set`/`unset` know.
fn global(key: &str) -> Option<&'static config::Def> {
    config::setting(key).filter(|d| d.global.is_some())
}

/// A top-level setting's value as YAML, and where it is from.
fn scalar(c: &Config, key: &str) -> Option<(Node, Option<config::Origin>)> {
    let f = global(key)?.global.as_ref()?;
    let (value, origin) = (f.get)(c).get()?;
    Some((val_node(value), origin))
}

/// A setting's value as YAML, as `show` writes it and `set` stores it.
fn val_node(v: config::Val) -> Node {
    match v {
        config::Val::Bool(b) => Node::bool(b),
        config::Val::Duration(d) => Node::string(&config::format_timeout(d)),
        config::Val::Forwards(specs) => forwards_node(&specs),
        config::Val::Path(p) => Node::string(&p),
    }
}

/// A list of networks as a one-line YAML list: `[172.16.0.0/16, fd00::/48]`
/// (acs-9yv).
fn networks_node(nets: &[LocalNet]) -> Node {
    let items = nets.iter().map(|n| Node::string(&n.to_string())).collect();
    Node {
        flow: true,
        ..Node::new(Value::Seq(items))
    }
}

/// A list of `-L` forwards as a one-line YAML list
/// (`[8080:localhost:80, 5432:db:5432]`), or the scalar `none` for an empty
/// one — the spelling that says "no forward" wherever a value is taken
/// (acs-odd), and which reads back as the empty list.
fn forwards_node(specs: &[String]) -> Node {
    if specs.is_empty() {
        return Node::string(config::NO_FORWARDS);
    }
    let items = specs.iter().map(|s| Node::string(s)).collect();
    Node {
        flow: true,
        ..Node::new(Value::Seq(items))
    }
}

/// `value` as the node for setting `key`, global or an alias's, checked
/// against its kind.
fn typed(key: &str, value: &str) -> Result<Node, String> {
    let d = config::setting(key).ok_or_else(|| unknown_key(key))?;
    let v = match d.kind {
        config::Kind::Bool => config::parse_bool(value)
            .map(config::Val::Bool)
            .ok_or_else(|| format!("{key} is true or false, not '{value}'"))?,
        config::Kind::Duration { min, max } => config::parse_duration(value, min, max)
            .map(config::Val::Duration)
            .map_err(|e| format!("{key}: {e}"))?,
        config::Kind::Forwards => config::parse_forwards(value)
            .map(config::Val::Forwards)
            .map_err(|e| format!("{key}: {e}"))?,
        // An empty `identity_file` names no key, and the file would not load
        // with one; what drops an alias's key is `host unset` (acs-cdal).
        config::Kind::Path if value.is_empty() => {
            return Err(format!(
                "{key} needs a key file, not an empty value \
                 (acs config host unset <alias> {key} removes it)"
            ))
        }
        config::Kind::Path => config::Val::Path(value.to_string()),
        // The one rule of a login name (and so an empty one is refused too).
        config::Kind::Name => config::login_name(value)
            .map(config::Val::Path)
            .map_err(|e| format!("{key}: {e}"))?,
        config::Kind::Alias => config::validate_alias(value)
            .map(|()| config::Val::Path(value.to_string()))
            .map_err(|e| format!("{key}: {e}"))?,
        config::Kind::Title => config::parse_title_prefix(value)
            .map(config::Val::Path)
            .map_err(|e| format!("{key}: {e}"))?,
    };
    Ok(val_node(v))
}

/// The text of a scalar node.
fn text(n: &Node) -> &str {
    match &n.value {
        Value::Scalar(s) => &s.text,
        _ => "",
    }
}

/// A setting's value on one line, as `get` prints it and `set` reports it:
/// a list comes back in the comma-separated form `set` takes (acs-odd).
fn value_text(n: &Node) -> String {
    match &n.value {
        Value::Seq(items) if items.is_empty() => config::NO_FORWARDS.to_string(),
        Value::Seq(items) => items.iter().map(text).collect::<Vec<_>>().join(","),
        _ => text(n).to_string(),
    }
}

/// What to do, parsed from the arguments after `config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Show,
    Path,
    Get(String),
    Set(String, String),
    Unset(String),
    HostList,
    HostAdd {
        alias: String,
        host: String,
        user: Option<String>,
        check: bool,
        identity_file: Option<String>,
        prefer: bool,
        persist: bool,
        local_networks: Vec<LocalNet>,
        knock: Option<Option<Knock>>,
        title_prefix: Option<String>,
    },
    HostRemove {
        alias: String,
        host: Option<String>,
    },
    HostSet {
        alias: String,
        key: String,
        value: String,
    },
    HostUnset {
        alias: String,
        key: String,
    },
    Help,
}

/// Which file an edit goes to: `--global` picks the global file over the
/// local one, `--local-file` the `config.local.yaml` beside it (acs-o3v6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Which {
    pub global: bool,
    pub local_file: bool,
}

impl Which {
    /// The file this picks, or a refusal when there is no home for a
    /// local one.
    fn file(self) -> Result<PathBuf, Error> {
        let base = if self.global {
            config::global_path()
        } else {
            local_file()?
        };
        Ok(if self.local_file {
            config::overlay(&base)
        } else {
            base
        })
    }

    /// The flags that pick `file`, one of `files` (global, its overlay,
    /// local, its overlay), as a hint names them.
    fn flags(file: &Path, files: &[PathBuf]) -> &'static str {
        match files.iter().position(|f| f == file) {
            Some(0) => "use --global",
            Some(1) => "use --global --local-file",
            Some(3) => "use --local-file",
            _ => "use neither --global nor --local-file",
        }
    }
}

/// Parse `acs config` arguments and the file they pick.
pub fn parse(args: &[OsString]) -> Result<(Cmd, Which), String> {
    let mut which = Which::default();
    let mut user = None;
    let mut check = None;
    let mut identity: Option<String> = None;
    let mut persist = false;
    let mut prefer = false;
    let mut networks: Option<String> = None;
    let mut knock = None;
    let mut title: Option<String> = None;
    let mut words = Vec::new();
    let mut it = args.iter().map(|a| a.to_string_lossy().into_owned());
    while let Some(a) = it.next() {
        match a.as_str() {
            "--global" => which.global = true,
            "--local-file" => which.local_file = true,
            "--user" => user = Some(it.next().ok_or("--user needs a login name")?),
            "--identity-file" => {
                identity = Some(it.next().ok_or("--identity-file needs a key file")?)
            }
            "--no-reachability-check" => check = Some(false),
            "--reachability-check" => check = Some(true),
            "--persist" => persist = true,
            "--prefer" => prefer = true,
            "--local-networks" => {
                networks = Some(it.next().ok_or("--local-networks needs a network")?)
            }
            "--knock" => {
                knock = Some(it.next().ok_or("--knock needs a sequence, or none")?);
            }
            "--title-prefix" => {
                title = Some(it.next().ok_or("--title-prefix needs a prefix, or none")?);
            }
            "-h" | "--help" => return Ok((Cmd::Help, which)),
            s if s.starts_with("--title-prefix=") => {
                title = Some(s["--title-prefix=".len()..].to_string())
            }
            s if s.starts_with("--knock=") => knock = Some(s["--knock=".len()..].to_string()),
            s if s.starts_with("--user=") => user = Some(s["--user=".len()..].to_string()),
            s if s.starts_with("--identity-file=") => {
                identity = Some(s["--identity-file=".len()..].to_string())
            }
            s if s.starts_with("--local-networks=") => {
                networks = Some(s["--local-networks=".len()..].to_string())
            }
            s if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unknown option {s} (see acs config --help)"))
            }
            _ => words.push(a),
        }
    }
    if identity.as_deref() == Some("") {
        return Err("--identity-file needs a key file".into());
    }
    let local_networks = match &networks {
        Some(text) => {
            let nets =
                config::parse_networks(text).map_err(|e| format!("--local-networks: {e}"))?;
            if nets.is_empty() {
                return Err("--local-networks needs a network".into());
            }
            nets
        }
        None => Vec::new(),
    };
    let knock = match &knock {
        Some(spec) => Some(knock::parse_spec(spec).map_err(|e| format!("--knock: {e}"))?),
        None => None,
    };
    let title_prefix = match &title {
        Some(t) => Some(config::parse_title_prefix(t).map_err(|e| format!("--title-prefix: {e}"))?),
        None => None,
    };
    let w: Vec<&str> = words.iter().map(String::as_str).collect();
    if let ["host", "set" | "unset", _, key, ..] = w.as_slice() {
        if *key != config::KNOCK && !config::alias_settings().any(|d| d.key == *key) {
            return Err(format!(
                "unknown alias setting '{key}' (settings: {})",
                config::key_list(config::alias_settings(), config::KNOCK)
            ));
        }
    }
    let host_opts = user.is_some()
        || check.is_some()
        || identity.is_some()
        || persist
        || prefer
        || networks.is_some()
        || knock.is_some()
        || title_prefix.is_some();
    let cmd = match w.as_slice() {
        ["show"] => Cmd::Show,
        ["path"] => Cmd::Path,
        ["help"] => Cmd::Help,
        ["get", key] => Cmd::Get(key.to_string()),
        ["set", key, value] => Cmd::Set(key.to_string(), value.to_string()),
        ["unset", key] => Cmd::Unset(key.to_string()),
        ["host", "list"] | ["host", "ls"] => Cmd::HostList,
        ["host", "add", alias, host] => Cmd::HostAdd {
            alias: alias.to_string(),
            host: host.to_string(),
            user,
            check: check.unwrap_or(true),
            identity_file: identity,
            prefer,
            persist,
            local_networks,
            knock,
            title_prefix,
        },
        ["host", "remove" | "rm", alias] => Cmd::HostRemove {
            alias: alias.to_string(),
            host: None,
        },
        ["host", "remove" | "rm", alias, host] => Cmd::HostRemove {
            alias: alias.to_string(),
            host: Some(host.to_string()),
        },
        // An empty value is for the setting to judge, as it is for `set`
        // (acs-cdal): `typed` refuses it by name where it means nothing.
        ["host", "set", alias, key, value] => Cmd::HostSet {
            alias: alias.to_string(),
            key: key.to_string(),
            value: value.to_string(),
        },
        ["host", "unset", alias, key] => Cmd::HostUnset {
            alias: alias.to_string(),
            key: key.to_string(),
        },
        [] => return Err("acs config needs a command (see acs config --help)".into()),
        _ => {
            return Err(format!(
                "bad arguments: acs config {} (see acs config --help)",
                w.join(" ")
            ))
        }
    };
    if host_opts && !matches!(cmd, Cmd::HostAdd { .. }) {
        return Err(
            "--user, --identity-file, --local-networks, --knock and --[no-]reachability-check go with acs config host add"
                .into(),
        );
    }
    Ok((cmd, which))
}

/// Entry point of `acs config` (arguments after `config`).
pub fn main(args: &[OsString]) -> ExitCode {
    let (cmd, which) = match parse(args) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("acs: {e}");
            return ExitCode::from(2);
        }
    };
    let target = if matches!(cmd, Cmd::Help) {
        Ok(config::global_path())
    } else {
        which.file()
    };
    match target.and_then(|t| run(&cmd, &t)) {
        Ok(out) => {
            crate::print_out(&out);
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("acs: {e}");
            ExitCode::from(e.code())
        }
    }
}

/// An error and its exit code: 2 for a request that cannot be done as asked,
/// 1 for a file that cannot be written.
#[derive(Debug)]
pub enum Error {
    Usage(String),
    Io(String),
}

impl Error {
    fn code(&self) -> u8 {
        match self {
            Error::Usage(_) => 2,
            Error::Io(_) => 1,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Usage(s) | Error::Io(s) => f.write_str(s),
        }
    }
}

impl From<String> for Error {
    fn from(s: String) -> Error {
        Error::Usage(s)
    }
}

/// The local file, or a refusal when there is no home to keep it in —
/// rather than a `.config/acs/config.yaml` under whatever directory acs
/// was started in (acs-36l0).
fn local_file() -> Result<PathBuf, Error> {
    config::local_file().ok_or_else(|| {
        Error::Usage(
            "HOME is not set, so there is no local configuration file (set HOME, or XDG_CONFIG_HOME to an absolute path)"
                .into(),
        )
    })
}

/// Run `cmd`, editing `target` if it edits; returns what to print.
pub fn run(cmd: &Cmd, target: &Path) -> Result<String, Error> {
    if let Cmd::Help = cmd {
        return Ok(format!("{USAGE}\n"));
    }
    // Every file the client reads, in its order (config::files), the
    // local pair required here: an edit or a view without it would
    // silently leave it out.
    let (global, local) = (config::global_path(), local_file()?);
    let files = [
        global.clone(),
        config::overlay(&global),
        local.clone(),
        config::overlay(&local),
    ];
    match cmd {
        Cmd::Help => unreachable!("answered above"),
        Cmd::Path => Ok(paths(&files)),
        Cmd::Show | Cmd::Get(_) | Cmd::HostList => {
            let c = Config::load_files(&files)?;
            match cmd {
                Cmd::Show => Ok(show(&c, &files)),
                Cmd::Get(key) => match (key.as_str(), scalar(&c, key)) {
                    (_, Some((n, _))) => Ok(format!("{}\n", value_text(&n))),
                    ("aliases", None) => Ok(host_list(&c)),
                    (other, None) => Err(unknown_key(other).into()),
                },
                _ => Ok(host_list(&c)),
            }
        }
        Cmd::Set(..)
        | Cmd::Unset(..)
        | Cmd::HostAdd { .. }
        | Cmd::HostRemove { .. }
        | Cmd::HostSet { .. }
        | Cmd::HostUnset { .. } => edit_file(cmd, target, &files),
    }
}

/// Apply the edit `cmd` to `target`, one of `files`, holding the target's
/// lock from the read to the rename (acs-f6nd).
fn edit_file(cmd: &Cmd, target: &Path, files: &[PathBuf]) -> Result<String, Error> {
    // Without the lock two edits at once both read the old file and the
    // second rename silently dropped the first edit. A lock on the file
    // itself would be useless: the write renames a new inode into place.
    let _lock = lock(target)?;
    // Each file is read and parsed once, here, and handed to every
    // check that needs it (acs-siqo): a host set used to parse both
    // files to find its alias, the target again to edit it, and the
    // other file again to check the two together.
    let mut docs: Vec<_> = files.iter().map(|f| config::read_doc(f)).collect();
    // A setting of an alias with no hosts anywhere would leave a
    // configuration the client refuses.
    if let Cmd::HostSet { alias, .. } = cmd {
        if Config::merge(files, &docs)?.alias(alias).is_none() {
            return Err(format!(
                "no alias '{alias}' (add its first host with: acs config host add {alias} <host>)"
            )
            .into());
        }
    }
    // Edited where it lies, not moved out.
    let at = files
        .iter()
        .position(|f| f == target)
        .expect("the target is one of the files");
    let mut doc = match std::mem::replace(&mut docs[at], Ok(None)) {
        Ok(d) => d.unwrap_or_else(empty_doc),
        Err(e) => return Err(e.into()),
    };
    // The other files only inform: a broken one is left alone.
    let theirs: Vec<Option<&Document>> = docs
        .iter()
        .map(|d| d.as_ref().ok().and_then(Option::as_ref))
        .collect();
    let msg = edit(&mut doc, cmd).map_err(|e| {
        // Point at another file when the thing is defined there: the last
        // one to define it, whose value is the one in effect.
        let hint = (0..files.len())
            .rev()
            .filter(|&i| i != at)
            .find_map(|i| defined_in(&files[i], files, theirs[i], cmd));
        match hint {
            Some(hint) => format!("{e}; {hint}"),
            None => e,
        }
    })?;
    together(&doc, at, files, &theirs)?;
    write(target, &doc)?;
    Ok(format!("{msg} in {}\n", pretty(target)))
}

/// Refuse an edit that leaves `doc`, the edited `files[at]`, merged with
/// `theirs` (every file as read), a configuration the client refuses: an
/// alias's identity_file in one file whose hosts were all in another. A
/// broken file is left to `write` (this one) or alone (the others).
fn together(
    doc: &Document,
    at: usize,
    files: &[PathBuf],
    theirs: &[Option<&Document>],
) -> Result<(), String> {
    let mut c = Config::default();
    for (i, f) in files.iter().enumerate() {
        if i == at {
            let _ = c.apply(f, &doc.root);
        } else if let Some(other) = theirs[i] {
            let _ = c.apply(f, &other.root);
        }
    }
    c.check()
        .map_err(|e| format!("{e} once this edit is made (not saved)"))
}

fn empty_doc() -> Document {
    Document {
        root: Node::new(Value::Null),
        tail: Vec::new(),
    }
}

fn unknown_key(k: &str) -> String {
    let hint = if config::HOST_KEYS.contains(&k) || k.starts_with("aliases.") {
        " (hosts are edited with acs config host add|remove|set|unset)"
    } else {
        ""
    };
    format!(
        "unknown setting '{k}' (settings: {}){hint}",
        config::key_list(config::globals(), "")
    )
}

/// A path with the home directory shown as `~`.
pub fn pretty(p: &Path) -> String {
    if let Some(home) = crate::sys::env_nonempty("HOME") {
        if let Ok(rest) = p.strip_prefix(&home) {
            return format!("~/{}", rest.display());
        }
    }
    p.display().to_string()
}

/// The files acs reads, in its order: each heading names a file, the line
/// under it the overlay read right after it.
fn paths(files: &[PathBuf]) -> String {
    let state = |p: &Path| if p.exists() { "" } else { " (not found)" };
    let mut out = String::new();
    for (i, f) in files.iter().enumerate() {
        let head = match i {
            0 => "global: ",
            2 => "local:  ",
            _ => "        ",
        };
        let name = if i == 0 || i == 1 {
            f.display().to_string()
        } else {
            pretty(f)
        };
        out.push_str(&format!("{head}{name}{}\n", state(f)));
    }
    out
}

// ---- reading ---------------------------------------------------------------

fn from(origin: &Option<config::Origin>) -> String {
    match origin {
        Some(o) => format!("# {}:{}", pretty(&o.file), o.line),
        None => "# default".into(),
    }
}

/// The merged configuration as YAML, each value commented with its origin.
pub fn show(c: &Config, files: &[PathBuf]) -> String {
    let mut root = Vec::new();
    for d in config::globals() {
        let (node, origin) = scalar(c, d.key).expect("a top-level setting");
        root.push((
            d.key.to_string(),
            Node {
                comment: Some(from(&origin)),
                ..node
            },
        ));
    }
    let mut aliases = Vec::new();
    for a in &c.hosts {
        let items = a
            .entries
            .iter()
            .map(|e| {
                let mut n = entry_node(e);
                if let Some(m) = n.value.map_mut() {
                    m[0].1.comment = Some(from(&Some(e.origin.clone())));
                }
                n
            })
            .collect();
        let list = Node::new(Value::Seq(items));
        // An alias with a setting of its own is written as a mapping.
        let mut settings = Vec::new();
        for d in config::alias_settings() {
            let f = d.alias.as_ref().expect("an alias setting");
            if let Some((value, origin)) = (f.get)(a).get() {
                settings.push((
                    d.key.to_string(),
                    Node {
                        comment: Some(from(&origin)),
                        ..val_node(value)
                    },
                ));
            }
        }
        if let Some(k) = &a.knock {
            settings.push((
                config::KNOCK.to_string(),
                Node {
                    comment: Some(from(&k.origin)),
                    ..knock_node(&k.value)
                },
            ));
        }
        let node = if settings.is_empty() {
            list
        } else {
            settings.push(("hosts".to_string(), list));
            Node::new(Value::Map(settings))
        };
        aliases.push((a.name.clone(), node));
    }
    if aliases.is_empty() {
        root.push((
            "aliases".to_string(),
            Node {
                comment: Some("# none".into()),
                flow: true,
                ..Node::new(Value::Map(Vec::new()))
            },
        ));
    } else {
        root.push(("aliases".to_string(), Node::new(Value::Map(aliases))));
    }
    let mut head = vec!["# acs configuration, merged from:".to_string()];
    for f in files {
        let state = if c.files.contains(f) {
            ""
        } else {
            " (not found)"
        };
        head.push(format!("#   {}{state}", pretty(f)));
    }
    yaml::emit(&Document {
        root: Node {
            before: head,
            ..Node::new(Value::Map(root))
        },
        tail: Vec::new(),
    })
}

/// One host entry as YAML: `host`, then `user`, `identity_file`,
/// `reachability_check`, `prefer`, `persist`, `local_networks`, `knock` and
/// `title_prefix` when they are not the defaults.
fn entry_node(e: &HostEntry) -> Node {
    let mut m = vec![("host".to_string(), Node::string(&e.host))];
    if let Some(u) = &e.user {
        m.push(("user".to_string(), Node::string(u)));
    }
    if let Some(key) = &e.identity_file {
        m.push(("identity_file".to_string(), Node::string(&key.value)));
    }
    if !e.reachability_check {
        m.push(("reachability_check".to_string(), Node::bool(false)));
    }
    if e.prefer {
        m.push(("prefer".to_string(), Node::bool(true)));
    }
    if let Some(p) = &e.persist {
        m.push(("persist".to_string(), Node::bool(p.value)));
    }
    if !e.local_networks.is_empty() {
        m.push((
            "local_networks".to_string(),
            networks_node(&e.local_networks),
        ));
    }
    if let Some(k) = &e.knock {
        m.push((config::KNOCK.to_string(), knock_node(&k.value)));
    }
    if let Some(t) = &e.title_prefix {
        m.push(("title_prefix".to_string(), Node::string(&t.value)));
    }
    Node::new(Value::Map(m))
}

/// A knock as the file spells it (KNOCK_DESIGN §6.1): `none`, the bare
/// sequence when the timing is the default, else a mapping that leaves the
/// default keys out.
fn knock_node(k: &Option<Knock>) -> Node {
    let Some(k) = k else {
        return Node::string(knock::NO_KNOCK);
    };
    let mut m = vec![("sequence".to_string(), Node::string(&k.to_string()))];
    for (key, v, default) in [
        ("delay", k.delay, knock::DEFAULT_DELAY),
        ("wait", k.wait, knock::DEFAULT_WAIT),
    ] {
        if v != default {
            m.push((key.to_string(), Node::string(&config::format_timeout(v))));
        }
    }
    if let Some(h) = &k.host {
        m.push(("host".to_string(), Node::string(h)));
    }
    // The sequence moved out, not cloned: nothing else clones a `Node`
    // (acs-fode).
    match m.len() {
        1 => m.swap_remove(0).1,
        _ => Node::new(Value::Map(m)),
    }
}

/// Every alias and its hosts, in the order they are tried, each with the
/// ssh key it is reached with (its own, or the alias's).
pub fn host_list(c: &Config) -> String {
    if c.hosts.is_empty() {
        return "no host aliases (add one with: acs config host add <alias> <host>)\n".into();
    }
    let mut rows = vec![[
        "ALIAS".to_string(),
        "HOST".into(),
        "USER".into(),
        "CHECK".into(),
        "IDENTITY".into(),
        "FROM".into(),
    ]];
    for a in &c.hosts {
        // In the order they are tried: preferred hosts first (DESIGN §7.3).
        let probe = match c.reachability_tcp_for(a).value {
            true => "tcp",
            false => "ping",
        };
        for e in crate::alias::ranked(&a.entries) {
            // Behind a jump nothing is checked from here (acs-s9hl).
            let mut check = match (&a.tunnel_via, e.reachability_check) {
                (Some(via), _) => format!("via:{}", via.value),
                (None, true) => probe.to_string(),
                (None, false) => "none".to_string(),
            };
            if e.prefer {
                check.push_str(" prefer");
            }
            // The count, never the ports: those are for `acs config show`.
            let knocks = e.knock.as_ref().or(a.knock.as_ref());
            if let Some(k) = knocks.and_then(|k| k.value.as_ref()) {
                let n = k.sequence.len();
                check.push_str(&format!(
                    " knock: {n} knock{}",
                    if n == 1 { "" } else { "s" }
                ));
            }
            rows.push([
                a.name.clone(),
                e.host.clone(),
                e.user
                    .as_ref()
                    .or(a.user.as_ref().map(|u| &u.value))
                    .map_or_else(|| "-".into(), Clone::clone),
                check,
                e.identity_file
                    .as_ref()
                    .or(a.identity_file.as_ref())
                    .map_or_else(|| "-".into(), |k| k.value.clone()),
                format!("{}:{}", pretty(&e.origin.file), e.origin.line),
            ]);
        }
    }
    let mut widths = [0usize; 6];
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    for r in &rows {
        let mut line = String::new();
        for (i, c) in r.iter().enumerate() {
            if i < 5 {
                line.push_str(&format!("{c:<w$}  ", w = widths[i]));
            } else {
                line.push_str(c);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Where `cmd`'s key or alias is defined in `other`, one of `files`, as a
/// hint for an edit that found nothing to change in its own file.
fn defined_in(
    other: &Path,
    files: &[PathBuf],
    doc: Option<&Document>,
    cmd: &Cmd,
) -> Option<String> {
    let map = doc?.root.value.map()?;
    let alias = |name: &str| {
        let (hi, ai) = alias_at(map, name)?;
        Some(&map[hi].1.value.map()?[ai].1)
    };
    let node = match cmd {
        Cmd::Unset(key) => &map.iter().find(|(k, _)| k == key)?.1,
        Cmd::HostRemove { alias: a, .. } => alias(a)?,
        Cmd::HostUnset { alias: a, key } => Some(alias(a)?)
            .filter(|n| is_alias_form(n))?
            .value
            .map()?
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, n)| n)?,
        _ => return None,
    };
    Some(format!(
        "it is set in {}:{} ({})",
        pretty(other),
        node.line,
        Which::flags(other, files)
    ))
}

// ---- editing ---------------------------------------------------------------

fn root_map(doc: &mut Document) -> Result<&mut Vec<(String, Node)>, String> {
    if doc.root.value == Value::Null {
        doc.root.value = Value::Map(Vec::new());
        doc.root.flow = false;
        // A file of comments only: they head the settings added below them.
        let tail = std::mem::take(&mut doc.tail);
        doc.root.before.extend(tail);
    }
    doc.root
        .value
        .map_mut()
        .ok_or_else(|| "the file does not hold 'key: value' settings; fix it by hand".into())
}

/// Where `alias` is in the root mapping `map`: the index of `aliases`, and
/// of the alias in it.
fn alias_at(map: &[(String, Node)], alias: &str) -> Option<(usize, usize)> {
    let hi = map.iter().position(|(k, _)| k == "aliases")?;
    let ai = map[hi]
        .1
        .value
        .map()?
        .iter()
        .position(|(a, _)| a == alias)?;
    Some((hi, ai))
}

/// Remove the alias at `ai` of the `aliases` at `hi`, and `aliases` with it
/// when it was the last.
///
/// `extra` is comment lines from inside the alias that nothing else holds
/// (acs-mrfq). Returns the comment lines that found no entry to go above, for
/// the end of the document.
fn remove_alias(
    map: &mut Vec<(String, Node)>,
    hi: usize,
    ai: usize,
    extra: Vec<String>,
) -> Vec<String> {
    let aliases = map[hi].1.value.map_mut().expect("a mapping");
    let orphans = remove_entry_with(aliases, ai, extra);
    if aliases.is_empty() {
        remove_entry_with(map, hi, orphans)
    } else {
        keep_comments(orphans, map.get_mut(hi + 1).map(|(_, n)| n))
    }
}

/// Apply an edit to `doc`; returns what was done.
pub fn edit(doc: &mut Document, cmd: &Cmd) -> Result<String, String> {
    let mut orphans = Vec::new();
    let done = edit_with(doc, cmd, &mut orphans);
    // Comment lines whose entry was the last of the file lead its end.
    doc.tail.splice(0..0, orphans);
    done
}

fn edit_with(doc: &mut Document, cmd: &Cmd, orphans: &mut Vec<String>) -> Result<String, String> {
    match cmd {
        Cmd::Set(key, value) => {
            if global(key).is_none() {
                return Err(unknown_key(key));
            }
            let node = typed(key, value)?;
            let shown = value_text(&node);
            let map = root_map(doc)?;
            match map.iter_mut().find(|(k, _)| k == key) {
                Some((_, n)) => {
                    n.flow = node.flow;
                    n.value = node.value;
                }
                None => map.push((key.clone(), node)),
            }
            Ok(format!("set {key} to {shown}"))
        }
        Cmd::Unset(key) => {
            if global(key).is_none() {
                return Err(unknown_key(key));
            }
            let map = root_map(doc)?;
            let Some(i) = map.iter().position(|(k, _)| k == key) else {
                return Err(format!("{key} is not set in this file"));
            };
            orphans.extend(remove_entry(map, i));
            Ok(format!("removed {key}"))
        }
        Cmd::HostAdd {
            alias,
            host,
            user,
            check,
            identity_file,
            prefer,
            persist,
            local_networks,
            knock,
            title_prefix,
        } => {
            config::validate_alias(alias)?;
            let entry = HostEntry {
                host: host.clone(),
                user: user.clone(),
                reachability_check: *check,
                prefer: *prefer,
                identity_file: identity_file.clone().map(|value| config::Setting {
                    value,
                    origin: None,
                }),
                persist: persist.then_some(config::Setting {
                    value: true,
                    origin: None,
                }),
                local_networks: local_networks.clone(),
                knock: knock.clone().map(|value| config::Setting {
                    value,
                    origin: None,
                }),
                title_prefix: title_prefix.clone().map(|value| config::Setting {
                    value,
                    origin: None,
                }),
                origin: config::Origin {
                    file: PathBuf::new(),
                    line: 0,
                },
                jump: None,
            };
            let items = entry_list(alias, alias_node(aliases_mut(doc)?, alias))?;
            if items.iter().any(|n| entry_host(n) == Some(host.as_str())) {
                return Err(format!("{host} is already a host of {alias}"));
            }
            items.push(entry_node(&entry));
            let place = match items.len() {
                1 => "its only host".to_string(),
                n => format!("host {n}"),
            };
            let key = match identity_file {
                Some(k) => format!(", with identity_file {k}"),
                None => String::new(),
            };
            Ok(format!(
                "added {} to {alias} as {place}{key}",
                entry.destination()
            ))
        }
        Cmd::HostSet { alias, key, value } => {
            config::validate_alias(alias)?;
            let new = if key == config::KNOCK {
                knock::parse_spec(value)
                    .map(|k| knock_node(&k))
                    .map_err(|e| format!("{key}: {e}"))?
            } else {
                typed(key, value)?
            };
            let shown = match &new.value {
                Value::Map(_) => value.to_string(),
                _ => value_text(&new),
            };
            let settings = alias_form(alias_node(aliases_mut(doc)?, alias));
            match settings.iter_mut().find(|(k, _)| k == key) {
                Some((_, n)) => {
                    n.flow = new.flow;
                    n.value = new.value;
                }
                // Settings go before the hosts.
                None => settings.insert(0, (key.clone(), new)),
            }
            Ok(format!("set {key} of {alias} to {shown}"))
        }
        Cmd::HostUnset { alias, key } => {
            let missing = || format!("{key} of {alias} is not set in this file");
            let map = root_map(doc)?;
            let (hi, ai) = alias_at(map, alias).ok_or_else(missing)?;
            let node = &mut map[hi].1.value.map_mut().expect("a mapping")[ai].1;
            if !is_alias_form(node) {
                return Err(missing());
            }
            let settings = node.value.map_mut().expect("a mapping");
            let ki = settings
                .iter()
                .position(|(k, _)| k == key)
                .ok_or_else(missing)?;
            orphans.extend(remove_entry(settings, ki));
            let left: Vec<String> = settings
                .iter()
                .filter(|(_, n)| n.value != Value::Null)
                .map(|(k, _)| k.clone())
                .collect();
            if left.is_empty() {
                // Only the setting was here: the hosts are in the other file.
                orphans.extend(remove_alias(map, hi, ai, Vec::new()));
                return Ok(format!(
                    "removed {key} of {alias}, and {alias}, which has no hosts in this file"
                ));
            }
            if left == ["hosts"] {
                // Back to the plain list of hosts.
                let i = settings.iter().position(|(k, _)| k == "hosts").unwrap();
                let (_, hosts) = settings.remove(i);
                node.value = hosts.value;
                node.flow = hosts.flow;
                // The comments of the `hosts:` line move with its value, or
                // they would be dropped with the line (acs-nau): the lines
                // above it go above the alias, and its trailing comment
                // joins the alias's own.
                node.before.extend(hosts.before);
                node.comment = match (node.comment.take(), hosts.comment) {
                    (Some(a), Some(b)) => Some(format!("{a} {b}")),
                    (a, b) => a.or(b),
                };
            }
            Ok(format!("removed {key} of {alias}"))
        }
        Cmd::HostRemove { alias, host } => {
            let map = root_map(doc)?;
            let Some((hi, ai)) = alias_at(map, alias) else {
                return Err(format!("no alias '{alias}' in this file"));
            };
            match host {
                None => {
                    orphans.extend(remove_alias(map, hi, ai, Vec::new()));
                    Ok(format!("removed alias {alias}"))
                }
                Some(h) => {
                    let node = &mut map[hi].1.value.map_mut().expect("a mapping")[ai].1;
                    let mut lost = Vec::new();
                    let (removed, empty) = match listed_hosts(node) {
                        None => (0, true),
                        Some(list) => {
                            let removed = match &mut list.value {
                                Value::Seq(items) => {
                                    let before = items.len();
                                    let mut i = 0;
                                    while i < items.len() {
                                        if entry_host(&items[i]) == Some(h.as_str()) {
                                            let gone = items.remove(i);
                                            lost.extend(keep_comments(
                                                gone.before,
                                                items.get_mut(i),
                                            ));
                                        } else {
                                            i += 1;
                                        }
                                    }
                                    before - items.len()
                                }
                                Value::Map(_) => usize::from(entry_host(list) == Some(h.as_str())),
                                _ => 0,
                            };
                            let empty = match &list.value {
                                Value::Seq(v) => v.is_empty(),
                                _ => true,
                            };
                            (removed, empty)
                        }
                    };
                    if removed == 0 {
                        return Err(format!("{h} is not a host of {alias} in this file"));
                    }
                    if empty {
                        orphans.extend(remove_alias(map, hi, ai, lost));
                        Ok(format!(
                            "removed {h}, the last host of {alias}, and the alias"
                        ))
                    } else {
                        // The comments above the last host go above the next alias.
                        let aliases = map[hi].1.value.map_mut().expect("a mapping");
                        let next = aliases.get_mut(ai + 1).map(|(_, n)| n);
                        orphans.extend(keep_comments(lost, next));
                        Ok(format!("removed {h} from {alias}"))
                    }
                }
            }
        }
        _ => unreachable!("not an edit"),
    }
}

/// The `aliases` mapping of `doc`, created if missing.
fn aliases_mut(doc: &mut Document) -> Result<&mut Vec<(String, Node)>, String> {
    let map = root_map(doc)?;
    let i = match map.iter().position(|(k, _)| k == "aliases") {
        Some(i) => i,
        None => {
            map.push(("aliases".into(), Node::new(Value::Null)));
            map.len() - 1
        }
    };
    let hosts = &mut map[i].1;
    if hosts.value == Value::Null {
        hosts.value = Value::Map(Vec::new());
    }
    hosts.flow = false;
    hosts
        .value
        .map_mut()
        .ok_or_else(|| "'aliases' is not a mapping of aliases; fix it by hand".into())
}

/// The node of `alias` in `aliases`, added empty if missing.
fn alias_node<'a>(aliases: &'a mut Vec<(String, Node)>, alias: &str) -> &'a mut Node {
    let i = match aliases.iter().position(|(a, _)| a == alias) {
        Some(i) => i,
        None => {
            aliases.push((alias.to_string(), Node::new(Value::Null)));
            aliases.len() - 1
        }
    };
    &mut aliases[i].1
}

/// Whether an alias's node is the mapping of its settings and `hosts`
/// rather than its list of hosts or its one host entry (DESIGN §7.2).
fn is_alias_form(n: &Node) -> bool {
    matches!(&n.value, Value::Map(m) if !m.iter().any(|(k, _)| k == "host"))
}

/// The node listing an alias's hosts: the alias's own, or its `hosts`.
fn listed_hosts(node: &mut Node) -> Option<&mut Node> {
    if !is_alias_form(node) {
        return Some(node);
    }
    node.value
        .map_mut()?
        .iter_mut()
        .find(|(k, _)| k == "hosts")
        .map(|(_, n)| n)
}

/// An alias's hosts as a block list to add to: one entry written without a
/// list becomes a list, and an alias written as a mapping gets `hosts` if
/// it has none.
fn entry_list<'a>(alias: &str, node: &'a mut Node) -> Result<&'a mut Vec<Node>, String> {
    let list = if is_alias_form(node) {
        node.flow = false;
        let settings = node.value.map_mut().expect("a mapping");
        let i = match settings.iter().position(|(k, _)| k == "hosts") {
            Some(i) => i,
            None => {
                settings.push(("hosts".into(), Node::new(Value::Null)));
                settings.len() - 1
            }
        };
        &mut settings[i].1
    } else {
        node
    };
    match &list.value {
        Value::Null => list.value = Value::Seq(Vec::new()),
        Value::Map(_) => {
            let single = Node {
                value: std::mem::replace(&mut list.value, Value::Null),
                flow: list.flow,
                ..Node::new(Value::Null)
            };
            list.value = Value::Seq(vec![single]);
        }
        _ => {}
    }
    list.flow = false;
    match &mut list.value {
        Value::Seq(items) => Ok(items),
        _ => Err(format!(
            "aliases.{alias} is not a list of hosts; fix it by hand"
        )),
    }
}

/// An alias's node as the mapping of its settings, its list of hosts (or
/// one entry, made a list) moved under `hosts`, so a setting can go beside
/// them.
fn alias_form(node: &mut Node) -> &mut Vec<(String, Node)> {
    if !is_alias_form(node) {
        let hosts = match std::mem::replace(&mut node.value, Value::Null) {
            Value::Null => None,
            single @ Value::Map(_) => Some(Node::new(Value::Seq(vec![Node {
                flow: node.flow,
                ..Node::new(single)
            }]))),
            list => Some(Node {
                flow: node.flow,
                ..Node::new(list)
            }),
        };
        node.value = Value::Map(
            hosts
                .map(|h| ("hosts".to_string(), h))
                .into_iter()
                .collect(),
        );
    }
    node.flow = false;
    node.value.map_mut().expect("a mapping")
}

/// The `host:` of a host entry node.
fn entry_host(n: &Node) -> Option<&str> {
    let m = n.value.map()?;
    match &m.iter().find(|(k, _)| k == "host")?.1.value {
        Value::Scalar(s) => Some(&s.text),
        _ => None,
    }
}

/// Remove entry `i`, keeping the comment lines above it for what follows.
/// Returns the lines that found no entry to go above.
fn remove_entry(map: &mut Vec<(String, Node)>, i: usize) -> Vec<String> {
    remove_entry_with(map, i, Vec::new())
}

/// [`remove_entry`], with `extra` comment lines kept after the entry's own.
fn remove_entry_with(map: &mut Vec<(String, Node)>, i: usize, extra: Vec<String>) -> Vec<String> {
    let (_, mut gone) = map.remove(i);
    gone.before.extend(extra);
    keep_comments(gone.before, map.get_mut(i).map(|(_, n)| n))
}

/// Put the comment lines of a removed node above the node that took its
/// place. When it was the last of its mapping or list, they go above the
/// next entry of the level above (the next alias for a host, the next
/// top-level setting for an alias); the lines that still find no entry are
/// returned, for the end of the document (acs-mrfq).
fn keep_comments(mut before: Vec<String>, next: Option<&mut Node>) -> Vec<String> {
    match next {
        Some(next) => {
            before.append(&mut next.before);
            next.before = before;
            Vec::new()
        }
        None => before,
    }
}

/// The file `path` leads to, following links by hand when it does not
/// exist yet (acs-5mmu).
fn real_path(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let mut real = path.to_path_buf();
    for _ in 0..40 {
        let Ok(to) = std::fs::read_link(&real) else {
            break;
        };
        real = real.parent().unwrap_or(Path::new("")).join(to);
    }
    real
}

/// A failure to write `what`, with the hint a global file needs.
fn io(e: std::io::Error, what: &Path) -> Error {
    let hint = if e.kind() == std::io::ErrorKind::PermissionDenied {
        " (run with sudo for --global)"
    } else {
        ""
    };
    Error::Io(format!("cannot write {}: {e}{hint}", what.display()))
}

/// Lock the configuration `path` against other edits (acs-f6nd): an
/// exclusive `flock` of `<file>.lock` beside the file it leads to, so two
/// links to one file share one lock. The lock file is left in place:
/// removing it would let a later edit lock a new inode while an earlier
/// one still holds the old.
fn lock(path: &Path) -> Result<crate::sys::Flock, Error> {
    let real = real_path(path);
    let dir = real.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| io(e, dir))?;
    let mut name = real.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let lock = dir.join(name);
    crate::sys::Flock::lock(&lock).map_err(|e| io(e, &lock))
}

/// Validate `doc` as a configuration file and write it in place atomically.
fn write(path: &Path, doc: &Document) -> Result<(), Error> {
    // Checked as edited, so an error names a line of the file on disk (or
    // none, for a value the edit added) rather than of the unsaved text
    // (acs-5mmu); the text is then checked to read back the same. Only a
    // file that is itself refused needs fixing by hand: when it reads
    // fine, the bad value came from the edit (acs-vz64).
    Config::default().apply(path, &doc.root).map_err(|e| {
        let file_ok = match config::read_doc(path) {
            Ok(Some(d)) => Config::default().apply(path, &d.root).is_ok(),
            Ok(None) => true,
            Err(_) => false,
        };
        let hint = if file_ok {
            ""
        } else {
            "; fix the file by hand"
        };
        Error::Usage(format!("{e} (not saved{hint})"))
    })?;
    let text = yaml::emit(doc);
    yaml::parse(&text)
        .map_err(|e| e.to_string())
        .and_then(|check| Config::default().apply(path, &check.root))
        .map_err(|e| Error::Io(format!("internal error: {e}")))?;
    // Edit the file the path leads to, not the link: a configuration
    // kept in dotfiles is reached through a symlink, and renaming over
    // the link would replace it with a regular file and leave the real
    // file behind (acs-q8e). A hard-linked file still gets a new inode,
    // as any atomic replace does. A link made before its file exists
    // does not canonicalize, so it is followed by hand (acs-5mmu).
    let real = real_path(path);
    let path = real.as_path();
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| io(e, dir))?;
    // 0600 when new, else the existing file's mode (acs-q4f). `fs::write`
    // used the process umask, typically 0644, and the mode was copied only
    // afterwards — so a brand new configuration stayed world-readable for
    // good. It holds no secret, but it is an inventory of the user's hosts,
    // login names and key paths, which is not everybody's business on a
    // shared machine.
    let mode = std::fs::metadata(path).map_or(0o600, |m| {
        use std::os::unix::fs::PermissionsExt as _;
        m.permissions().mode() & 0o7777
    });
    crate::sys::write_atomic(path, mode, text.as_bytes()).map_err(|e| io(e, path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// acs-q4f: a configuration acs creates is private. It used to be
    /// written at the process umask, typically 0644, with the mode copied
    /// on only afterwards — so a brand new one stayed world-readable for
    /// good. It holds no secret, but it is an inventory of the user's
    /// hosts, login names and key paths.
    #[test]
    fn a_configuration_acs_creates_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let t = crate::testutil::TempDir::new();
        let path = t.path().join("config.yaml");

        let doc = crate::yaml::parse("update_check: false\n").unwrap();
        write(&path, &doc).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "a new config is {:o}", mode & 0o777);

        // An existing file keeps the mode its owner chose, wider or not.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        write(&path, &doc).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o640, "the file's own mode was not kept");
    }

    /// acs-f6nd: two `acs config` edits at once used to both succeed with
    /// the second silently dropping the first, each having read the file
    /// before the other renamed its edit into place. Two writers adding
    /// hosts under different aliases must keep every host.
    #[test]
    fn concurrent_edits_of_one_file_all_survive() {
        let t = crate::testutil::TempDir::new();
        let files = [t.path().join("global.yaml"), t.path().join("local.yaml")];
        let n = 40;
        std::thread::scope(|s| {
            for alias in ["left", "right"] {
                let files = &files;
                s.spawn(move || {
                    for i in 0..n {
                        let c = cmd(&format!("host add {alias} {alias}{i}.lan"));
                        edit_file(&c, &files[1], files).unwrap();
                    }
                });
            }
        });
        let text = std::fs::read_to_string(&files[1]).unwrap();
        for alias in ["left", "right"] {
            for i in 0..n {
                let host = format!("host: {alias}{i}.lan\n");
                assert!(text.contains(&host), "{host:?} was lost:\n{text}");
            }
        }
        // The lock lives beside the file, under the file's own name.
        assert!(t.path().join("local.yaml.lock").exists());
    }

    /// acs-8l1v.5: an alias's knock is written as the scalar when the
    /// timing is the default, as a mapping of what differs otherwise, in
    /// place over its comment, and `unset` takes it out again.
    #[test]
    fn a_knock_is_set_and_unset_on_an_alias() {
        let src = "aliases:\n  lab:\n    - host: a\n";
        assert_eq!(
            apply(src, "host set lab knock 7000,8000:udp,9000").unwrap(),
            "aliases:\n  lab:\n    knock: 7000,8000:udp,9000\n    hosts:\n      - host: a\n"
        );
        let mapped = apply(src, "host set lab knock 1,2/delay=100ms/wait=1s/host=jump").unwrap();
        assert_eq!(
            mapped,
            "aliases:\n  lab:\n    knock:\n      sequence: 1,2\n      delay: 100ms\n      wait: 1s\n      host: jump\n    hosts:\n      - host: a\n"
        );
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(&f, &mapped).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let k = c
            .alias("lab")
            .unwrap()
            .knock
            .clone()
            .unwrap()
            .value
            .unwrap();
        assert_eq!(k.wait, std::time::Duration::from_secs(1));
        assert_eq!(k.host.as_deref(), Some("jump"));
        // In place, keeping the comment; the default timing is the scalar.
        let commented = "aliases:\n  lab:\n    knock: 1,2 # old\n    hosts:\n      - host: a\n";
        assert_eq!(
            apply(commented, "host set lab knock 3,4").unwrap(),
            commented.replace("1,2", "3,4")
        );
        assert_eq!(
            apply(commented, "host set lab knock none").unwrap(),
            commented.replace("1,2", "none")
        );
        assert_eq!(
            apply(commented, "host unset lab knock").unwrap(),
            "aliases:\n  lab:\n    - host: a\n"
        );
    }

    #[test]
    fn a_bad_knock_is_refused_by_name() {
        let e = apply("", "host set lab knock 7000,,9000").unwrap_err();
        assert!(e.starts_with("knock: "), "{e}");
        assert!(apply("", "host set lab knock 1/wait=1h").is_err());
        let e = parse(&args("host add a h --knock x")).unwrap_err();
        assert!(e.starts_with("--knock: "), "{e}");
        let e = parse(&args("host list --knock 1,2")).unwrap_err();
        assert!(e.contains("--knock"), "{e}");
        // Not a top-level setting.
        assert!(apply("", "set knock 1,2").is_err());
    }

    #[test]
    fn host_add_knock_writes_the_entry_and_list_counts_without_ports() {
        assert_eq!(
            apply("", "host add g h --knock 7000,8000:udp,9000").unwrap(),
            "aliases:\n  g:\n    - host: h\n      knock: 7000,8000:udp,9000\n"
        );
        assert_eq!(
            apply("", "host add g h --knock none").unwrap(),
            "aliases:\n  g:\n    - host: h\n      knock: none\n"
        );
        assert_eq!(
            apply("", "host add g h --knock 1,2/wait=1s").unwrap(),
            "aliases:\n  g:\n    - host: h\n      knock:\n        sequence: 1,2\n        wait: 1s\n"
        );
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(
            &f,
            "aliases:\n  g:\n    knock: 5,6\n    hosts:\n      - host: a\n      - host: b\n        knock: none\n      - host: c\n        prefer: true\n        knock: 1,2,3\n",
        )
        .unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let out = host_list(&c);
        assert!(out.contains("ping prefer knock: 3 knocks"), "{out}");
        assert!(out.contains("ping knock: 2 knocks"), "{out}");
        assert_eq!(out.matches("knock").count(), 4, "{out}");
        assert!(!out.contains("5,6") && !out.contains("1,2,3"), "{out}");
        // `show` prints the file's knocks, the alias's and the entry's.
        let shown = show(&c, &[f.clone(), f]);
        assert!(shown.contains("    knock: 5,6 # "), "{shown}");
        assert!(shown.contains("knock: 1,2,3\n"), "{shown}");
    }

    /// acs-gydj: the help names every setting of the table, at each level
    /// it has one, so a new row cannot go undocumented.
    #[test]
    fn the_usage_names_every_setting() {
        // The commands above the settings name `--user` and the like.
        let (globals, aliases) = USAGE
            .split_once("\nsettings:")
            .and_then(|(_, rest)| rest.split_once("alias settings:"))
            .expect("an alias settings section");
        let aliases = aliases.split_once("host settings:").unwrap().0;
        for d in config::SETTINGS {
            assert_eq!(
                d.global.is_some(),
                globals.contains(d.key),
                "{} in the settings",
                d.key
            );
            assert_eq!(
                d.alias.is_some(),
                aliases.contains(d.key),
                "{} in the alias settings",
                d.key
            );
        }
    }

    fn args(s: &str) -> Vec<OsString> {
        s.split_whitespace().map(OsString::from).collect()
    }

    fn cmd(s: &str) -> Cmd {
        parse(&args(s)).unwrap().0
    }

    fn apply(src: &str, c: &str) -> Result<String, String> {
        let mut doc = yaml::parse(src).unwrap();
        edit(&mut doc, &cmd(c))?;
        Ok(yaml::emit(&doc))
    }

    /// Regression (acs-nau): collapsing an alias back to a plain list of
    /// hosts kept the value but dropped the `hosts:` line's comments.
    #[test]
    fn unsetting_the_last_setting_keeps_the_hosts_comments() {
        let src = "\
aliases:
  d: # dev
    identity_file: k
    # the hosts of d
    hosts: # the list
      - host: a # at home
";
        assert_eq!(
            apply(src, "host unset d identity_file").unwrap(),
            "\
aliases:
  # the hosts of d
  d: # dev # the list
    - host: a # at home
"
        );
        // With no comment on the alias, the hosts' comment becomes its own.
        let src = "aliases:\n  d:\n    identity_file: k\n    hosts: # the list\n      - host: a\n";
        assert_eq!(
            apply(src, "host unset d identity_file").unwrap(),
            "aliases:\n  d: # the list\n    - host: a\n"
        );
    }

    #[test]
    fn parses_every_subcommand() {
        assert_eq!(cmd("show"), Cmd::Show);
        assert_eq!(cmd("path"), Cmd::Path);
        assert_eq!(
            cmd("get install_on_remote"),
            Cmd::Get("install_on_remote".into())
        );
        assert_eq!(
            cmd("set install_on_remote false"),
            Cmd::Set("install_on_remote".into(), "false".into())
        );
        assert_eq!(cmd("unset x"), Cmd::Unset("x".into()));
        assert_eq!(cmd("host list"), Cmd::HostList);
        assert_eq!(
            cmd("host add devbox devbox.lan --user me --no-reachability-check"),
            Cmd::HostAdd {
                alias: "devbox".into(),
                host: "devbox.lan".into(),
                user: Some("me".into()),
                check: false,
                identity_file: None,
                prefer: false,
                persist: false,
                local_networks: Vec::new(),
                knock: None,
                title_prefix: None
            }
        );
        assert_eq!(
            cmd("host add devbox devbox.lan --reachability-check --user=me --identity-file=~/k"),
            Cmd::HostAdd {
                alias: "devbox".into(),
                host: "devbox.lan".into(),
                user: Some("me".into()),
                check: true,
                identity_file: Some("~/k".into()),
                prefer: false,
                persist: false,
                local_networks: Vec::new(),
                knock: None,
                title_prefix: None
            }
        );
        assert_eq!(
            cmd("host add devbox devbox.lan --identity-file /keys/k --persist"),
            Cmd::HostAdd {
                alias: "devbox".into(),
                host: "devbox.lan".into(),
                user: None,
                check: true,
                identity_file: Some("/keys/k".into()),
                prefer: false,
                persist: true,
                local_networks: Vec::new(),
                knock: None,
                title_prefix: None
            }
        );
        // acs-9yv: the networks that make this entry the local one.
        assert_eq!(
            cmd("host add devbox devbox.lan --local-networks 172.16.8.2/16,fd00::/48"),
            Cmd::HostAdd {
                alias: "devbox".into(),
                host: "devbox.lan".into(),
                user: None,
                check: true,
                identity_file: None,
                prefer: false,
                persist: false,
                local_networks: vec![
                    LocalNet::parse("172.16.8.2/16").unwrap(),
                    LocalNet::parse("fd00::/48").unwrap(),
                ],
                knock: None,
                title_prefix: None
            }
        );
        for (line, want) in [
            (
                "host add devbox devbox.lan --local-networks 172.16.0.0",
                "--local-networks: expected a network",
            ),
            (
                "host add devbox devbox.lan --local-networks 10.0.0.0/8,::/0",
                "a /0 network is every address",
            ),
            (
                "host add devbox devbox.lan --local-networks=,",
                "--local-networks needs a network",
            ),
            (
                "host set d local_networks 172.16.0.0/16",
                "unknown alias setting 'local_networks'",
            ),
        ] {
            let e = parse(&args(line)).unwrap_err();
            assert!(e.contains(want), "{line}: {e}");
        }
        assert_eq!(
            cmd("host set devbox identity_file ~/.ssh/id_devbox"),
            Cmd::HostSet {
                alias: "devbox".into(),
                key: "identity_file".into(),
                value: "~/.ssh/id_devbox".into()
            }
        );
        assert_eq!(
            cmd("host unset devbox identity_file"),
            Cmd::HostUnset {
                alias: "devbox".into(),
                key: "identity_file".into()
            }
        );
        assert_eq!(
            cmd("host rm devbox"),
            Cmd::HostRemove {
                alias: "devbox".into(),
                host: None
            }
        );
        assert_eq!(
            parse(&args("--global host list")).unwrap(),
            (
                Cmd::HostList,
                Which {
                    global: true,
                    local_file: false
                }
            )
        );
        assert_eq!(cmd("--help"), Cmd::Help);
    }

    #[test]
    fn bad_arguments_are_explained() {
        for (a, want) in [
            ("", "needs a command"),
            ("frobnicate", "bad arguments"),
            ("get", "bad arguments"),
            ("set install_on_remote", "bad arguments"),
            ("show --user me", "go with acs config host add"),
            ("host add a", "bad arguments"),
            ("show --bogus", "unknown option --bogus"),
            ("host add a b --user", "--user needs"),
            ("host add a b --identity-file", "--identity-file needs"),
            ("host add a b --identity-file=", "--identity-file needs"),
            (
                "host remove a --identity-file k",
                "go with acs config host add",
            ),
            ("host set a port 22", "unknown alias setting 'port'"),
            ("host unset a port", "unknown alias setting 'port'"),
            ("host set a identity_file", "bad arguments"),
        ] {
            let e = parse(&args(a)).unwrap_err();
            assert!(e.contains(want), "{a}: {e}");
        }
    }

    #[test]
    fn an_empty_alias_value_is_parsed_as_the_global_one_is() {
        // acs-cdal: the per-alias form refused '' as "bad arguments" while
        // the global form took it; the setting's own check judges it now.
        let words = |w: &[&str]| -> Vec<OsString> { w.iter().map(OsString::from).collect() };
        assert_eq!(
            parse(&words(&["host", "set", "a", "local_forwards", ""])).unwrap(),
            (
                Cmd::HostSet {
                    alias: "a".into(),
                    key: "local_forwards".into(),
                    value: String::new(),
                },
                Which::default()
            )
        );
        assert_eq!(
            parse(&words(&["set", "local_forwards", ""])).unwrap(),
            (
                Cmd::Set("local_forwards".into(), String::new()),
                Which::default()
            )
        );
    }

    #[test]
    fn an_empty_value_is_judged_by_its_setting() {
        // acs-cdal: the same answer for a setting whether global or an
        // alias's, and a refusal that names the setting.
        for (key, want) in [
            ("persist", "persist is true or false, not ''"),
            (
                "reachability_timeout",
                "reachability_timeout: expected a duration",
            ),
            (
                "identity_file",
                "identity_file needs a key file, not an empty value",
            ),
        ] {
            let e = typed(key, "").unwrap_err();
            assert!(e.contains(want), "{key}: {e}");
        }
        assert_eq!(value_text(&typed("local_forwards", "").unwrap()), "none");
    }

    #[test]
    fn set_replaces_in_place_and_keeps_comments() {
        let src = "# mine\ninstall_on_remote: true # was on\naliases:\n  a:\n    - host: x\n";
        assert_eq!(
            apply(src, "set install_on_remote false").unwrap(),
            "# mine\ninstall_on_remote: false # was on\naliases:\n  a:\n    - host: x\n"
        );
        // A new setting goes at the end.
        assert_eq!(
            apply("# empty\n", "set install_on_remote FALSE").unwrap(),
            "# empty\ninstall_on_remote: false\n"
        );
        let e = apply("", "set install_on_remote maybe").unwrap_err();
        assert!(e.contains("true or false, not 'maybe'"), "{e}");
        let e = apply("", "set port 22").unwrap_err();
        assert!(e.contains("unknown setting 'port'"), "{e}");
        let e = apply("", "set host x").unwrap_err();
        assert!(e.contains("acs config host add"), "{e}");
    }

    #[test]
    fn unset_removes_and_leaves_the_comments_above_for_what_follows() {
        let src = "install_on_remote: false\n# the hosts\naliases:\n  a:\n    - host: x\n";
        let out = apply(src, "unset install_on_remote").unwrap();
        assert_eq!(out, "# the hosts\naliases:\n  a:\n    - host: x\n");
        let e = apply(&out, "unset install_on_remote").unwrap_err();
        assert!(e.contains("not set in this file"), "{e}");
    }

    /// Regression (acs-mrfq): the comment above the last entry of a mapping
    /// was dropped with it; it goes above the next entry of the level above,
    /// or to the end of the document.
    #[test]
    fn unset_of_the_last_setting_keeps_its_header_comment() {
        let src = "install_on_remote: true\n# about the check\nupdate_check: false\n";
        assert_eq!(
            apply(src, "unset update_check").unwrap(),
            "install_on_remote: true\n# about the check\n"
        );
    }

    #[test]
    fn removing_the_last_host_keeps_the_comment_above_it() {
        // The list keeps a host: the comment moves above the next alias.
        let src =
            "aliases:\n  a:\n    - host: x\n    # the spare\n    - host: y\n  b:\n    - host: z\n";
        assert_eq!(
            apply(src, "host remove a y").unwrap(),
            "aliases:\n  a:\n    - host: x\n  # the spare\n  b:\n    - host: z\n"
        );
        // The last alias: the comment ends the document.
        let src = "aliases:\n  a:\n    - host: x\n    # the spare\n    - host: y\n";
        assert_eq!(
            apply(src, "host remove a y").unwrap(),
            "aliases:\n  a:\n    - host: x\n# the spare\n"
        );
        // Removing the whole alias, with a header above it.
        let src = "aliases:\n  a:\n    - host: x\n  # the b alias\n  b:\n    - host: z\n";
        assert_eq!(
            apply(src, "host remove b").unwrap(),
            "aliases:\n  a:\n    - host: x\n# the b alias\n"
        );
        // Removing the only host takes the alias and `aliases`, not the header.
        let src = "# my hosts\naliases:\n  # box\n  a:\n    - host: x\n";
        assert_eq!(
            apply(src, "host remove a x").unwrap(),
            "# my hosts\n# box\n"
        );
    }

    #[test]
    fn host_add_creates_appends_and_refuses_duplicates() {
        let out = apply("install_on_remote: true\n", "host add devbox devbox.lan").unwrap();
        assert_eq!(
            out,
            "install_on_remote: true\naliases:\n  devbox:\n    - host: devbox.lan\n"
        );
        let out = apply(
            &out,
            "host add devbox devbox.example.com --user me --no-reachability-check",
        )
        .unwrap();
        assert_eq!(
            out,
            "install_on_remote: true\naliases:\n  devbox:\n    - host: devbox.lan\n    - host: devbox.example.com\n      user: me\n      reachability_check: false\n"
        );
        let e = apply(&out, "host add devbox devbox.lan").unwrap_err();
        assert!(e.contains("already a host of devbox"), "{e}");
        let e = apply("", "host add a@b x").unwrap_err();
        assert!(e.contains("bad alias name"), "{e}");
    }

    #[test]
    fn host_add_turns_a_single_entry_into_a_list() {
        let out = apply(
            "aliases:\n  nas: {host: nas.lan}\n",
            "host add nas nas.example.com",
        )
        .unwrap();
        assert_eq!(
            out,
            "aliases:\n  nas:\n    - {host: nas.lan}\n    - host: nas.example.com\n"
        );
    }

    #[test]
    fn host_remove_one_host_or_the_alias() {
        let src = "aliases:\n  d:\n    - host: a\n    - host: b\n  e:\n    - host: c\n";
        assert_eq!(
            apply(src, "host remove d a").unwrap(),
            "aliases:\n  d:\n    - host: b\n  e:\n    - host: c\n"
        );
        assert_eq!(
            apply(src, "host remove d").unwrap(),
            "aliases:\n  e:\n    - host: c\n"
        );
        // The last host takes the alias with it, and the last alias `aliases`.
        assert_eq!(
            apply("aliases:\n  e:\n    - host: c\n", "host remove e c").unwrap(),
            ""
        );
        let e = apply(src, "host remove d zz").unwrap_err();
        assert!(e.contains("zz is not a host of d"), "{e}");
        let e = apply(src, "host remove nope").unwrap_err();
        assert!(e.contains("no alias 'nope'"), "{e}");
    }

    #[test]
    fn host_add_with_a_key() {
        assert_eq!(
            apply("", "host add d a --user me --identity-file ~/.ssh/id_a").unwrap(),
            "aliases:\n  d:\n    - host: a\n      user: me\n      identity_file: ~/.ssh/id_a\n"
        );
        let mut doc = yaml::parse("").unwrap();
        let msg = edit(&mut doc, &cmd("host add d a --identity-file /k")).unwrap();
        assert_eq!(msg, "added a to d as its only host, with identity_file /k");
    }

    #[test]
    fn host_set_moves_the_hosts_under_the_alias_and_unset_moves_them_back() {
        let src = "aliases:\n  # the dev box\n  d: # mine\n    - host: a\n    - host: b\n";
        let set = apply(src, "host set d identity_file ~/.ssh/id_d").unwrap();
        assert_eq!(
            set,
            "aliases:\n  # the dev box\n  d: # mine\n    identity_file: ~/.ssh/id_d\n    hosts:\n      - host: a\n      - host: b\n"
        );
        // Set again: replaced in place.
        assert_eq!(
            apply(&set, "host set d identity_file /k").unwrap(),
            set.replace("~/.ssh/id_d", "/k")
        );
        // Adding and removing hosts works on the alias's `hosts`.
        let added = apply(&set, "host add d c").unwrap();
        assert!(
            added.ends_with("      - host: b\n      - host: c\n"),
            "{added}"
        );
        assert_eq!(
            apply(&set, "host remove d a").unwrap(),
            "aliases:\n  # the dev box\n  d: # mine\n    identity_file: ~/.ssh/id_d\n    hosts:\n      - host: b\n"
        );
        // The last host takes the alias, key and all; its header comment stays.
        assert_eq!(
            apply(&apply(&set, "host remove d a").unwrap(), "host remove d b").unwrap(),
            "# the dev box\n"
        );
        assert_eq!(apply(&set, "host unset d identity_file").unwrap(), src);
        let e = apply(src, "host unset d identity_file").unwrap_err();
        assert!(
            e.contains("identity_file of d is not set in this file"),
            "{e}"
        );
    }

    /// acs-1ncw: `title_prefix` is set, read back with its trailing space,
    /// checked, set on an alias and on a host as it is added.
    #[test]
    fn title_prefix_is_set_checked_and_written_on_every_level() {
        let mut doc = yaml::parse("").unwrap();
        let set_cmd = Cmd::Set("title_prefix".into(), "{alias}: ".into());
        assert_eq!(
            edit(&mut doc, &set_cmd).unwrap(),
            "set title_prefix to {alias}: "
        );
        let set = yaml::emit(&doc);
        assert_eq!(set, "title_prefix: \"{alias}: \"\n");
        let c = {
            let doc = yaml::parse(&set).unwrap();
            let mut c = Config::default();
            c.apply(Path::new("x"), &doc.root).unwrap();
            c
        };
        assert_eq!(c.title_prefix.value, "{alias}: ");
        assert_eq!(
            value_text(&scalar(&c, "title_prefix").unwrap().0),
            "{alias}: "
        );
        assert_eq!(
            value_text(&scalar(&Config::default(), "title_prefix").unwrap().0),
            "none"
        );
        let e = apply("", "set title_prefix {who}").unwrap_err();
        assert!(
            e.contains("title_prefix: unknown placeholder '{who}'"),
            "{e}"
        );
        let e = typed("title_prefix", "").unwrap_err();
        assert!(e.contains("or none for none"), "{e}");
        assert_eq!(
            apply(
                "aliases:\n  d: [{host: a}]\n",
                "host set d title_prefix none"
            )
            .unwrap(),
            "aliases:\n  d:\n    title_prefix: none\n    hosts: [{host: a}]\n"
        );
        assert_eq!(
            cmd("host add d b --title-prefix [{host}]"),
            Cmd::HostAdd {
                alias: "d".into(),
                host: "b".into(),
                user: None,
                check: true,
                identity_file: None,
                prefer: false,
                persist: false,
                local_networks: Vec::new(),
                knock: None,
                title_prefix: Some("[{host}]".into()),
            }
        );
        let added = apply("", "host add d b --title-prefix=[{host}]").unwrap();
        assert_eq!(
            added,
            "aliases:\n  d:\n    - host: b\n      title_prefix: \"[{host}]\"\n"
        );
        let doc = yaml::parse(&added).unwrap();
        let mut c = Config::default();
        c.apply(Path::new("x"), &doc.root).unwrap();
        let d = c.alias("d").unwrap();
        assert_eq!(
            c.title_prefix_for(Some(d), Some(&d.entries[0])).value,
            "[{host}]"
        );
        let e = parse(&args("host add d b --title-prefix {x}")).unwrap_err();
        assert!(e.starts_with("--title-prefix: unknown placeholder"), "{e}");
    }

    #[test]
    fn host_set_takes_every_alias_setting_with_its_type() {
        assert_eq!(
            cmd("host set d redraw_on_reconnect false"),
            Cmd::HostSet {
                alias: "d".into(),
                key: "redraw_on_reconnect".into(),
                value: "false".into()
            }
        );
        let src = "aliases:\n  d:\n    - host: a\n";
        let set = apply(src, "host set d redraw_on_reconnect FALSE").unwrap();
        assert_eq!(
            set,
            "aliases:\n  d:\n    redraw_on_reconnect: false\n    hosts:\n      - host: a\n"
        );
        let e = apply(src, "host set d redraw_on_reconnect off").unwrap_err();
        assert!(
            e.contains("redraw_on_reconnect is true or false, not 'off'"),
            "{e}"
        );
        // Beside the key; unsetting one keeps the other and the mapping.
        let both = apply(&set, "host set d identity_file /k").unwrap();
        assert_eq!(
            both,
            "aliases:\n  d:\n    identity_file: /k\n    redraw_on_reconnect: false\n    hosts:\n      - host: a\n"
        );
        assert_eq!(
            apply(&both, "host unset d redraw_on_reconnect").unwrap(),
            "aliases:\n  d:\n    identity_file: /k\n    hosts:\n      - host: a\n"
        );
        // The last setting gone, the alias is its list of hosts again.
        assert_eq!(
            apply(&set, "host unset d redraw_on_reconnect").unwrap(),
            src
        );
        let e = parse(&args("host set d command_bell false")).unwrap_err();
        assert!(
            e.contains("unknown alias setting 'command_bell' (settings: identity_file, user, redraw_on_reconnect, reachability_timeout, reachability_tcp, persist, reachability_interval, prefer_local_network, local_forwards, tunnel_via, title_prefix, knock)"),
            "{e}"
        );
    }

    #[test]
    fn host_set_on_one_entry_or_an_alias_of_the_other_file() {
        // One entry without a list becomes the alias's first host.
        assert_eq!(
            apply(
                "aliases:\n  nas: {host: nas.lan}\n",
                "host set nas identity_file k"
            )
            .unwrap(),
            "aliases:\n  nas:\n    identity_file: k\n    hosts:\n      - {host: nas.lan}\n"
        );
        // An alias whose hosts are in the other file: the key alone.
        let only = apply("update_check: false\n", "host set d identity_file k").unwrap();
        assert_eq!(
            only,
            "update_check: false\naliases:\n  d:\n    identity_file: k\n"
        );
        let doc = yaml::parse(&only).unwrap();
        Config::default().apply(Path::new("x"), &doc.root).unwrap();
        // Unsetting it takes the alias, and an empty `aliases`, too.
        let mut doc = yaml::parse(&only).unwrap();
        let msg = edit(&mut doc, &cmd("host unset d identity_file")).unwrap();
        assert_eq!(yaml::emit(&doc), "update_check: false\n");
        assert!(msg.contains("which has no hosts in this file"), "{msg}");
        // Adding a host to it gives it `hosts`.
        assert_eq!(
            apply(&only, "host add d a").unwrap(),
            "update_check: false\naliases:\n  d:\n    identity_file: k\n    hosts:\n      - host: a\n"
        );
    }

    #[test]
    fn host_list_is_a_table_in_trial_order() {
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(
            &f,
            "aliases:\n  devbox:\n    - host: devbox.lan\n    - host: devbox.example.com\n      user: me\n      reachability_check: false\n  lab:\n    identity_file: /k/lab\n    hosts:\n      - host: lab1\n        identity_file: /k/lab1\n      - host: lab2\n",
        )
        .unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let out = host_list(&c);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "ALIAS   HOST                USER  CHECK  IDENTITY  FROM"
        );
        assert!(
            lines[1].starts_with("devbox  devbox.lan          -     ping   -         "),
            "{out}"
        );
        assert!(lines[1].ends_with("c.yaml:3"), "{out}");
        assert!(
            lines[2].starts_with("devbox  devbox.example.com  me    none   -         "),
            "{out}"
        );
        // Each host's key: its own, or the alias's.
        assert!(
            lines[3].starts_with("lab     lab1                -     ping   /k/lab1   "),
            "{out}"
        );
        assert!(
            lines[4].starts_with("lab     lab2                -     ping   /k/lab    "),
            "{out}"
        );
        assert_eq!(
            host_list(&Config::default()),
            "no host aliases (add one with: acs config host add <alias> <host>)\n"
        );
    }

    /// acs-h4p4: an alias's `user` is set and unset like its key, checked
    /// as a login name, and listed for the hosts that name none.
    #[test]
    fn an_alias_user_is_set_unset_checked_and_listed() {
        let src = "aliases:\n  d:\n    - host: a\n    - host: b\n      user: me\n";
        let set = apply(src, "host set d user svc").unwrap();
        assert_eq!(
            set,
            "aliases:\n  d:\n    user: svc\n    hosts:\n      - host: a\n      - host: b\n        user: me\n"
        );
        assert_eq!(apply(&set, "host unset d user").unwrap(), src);
        for bad in ["", "a b", "a@b"] {
            let e = typed("user", bad).unwrap_err();
            assert!(e.contains("user: bad login name"), "{bad:?}: {e}");
        }
        let e = apply(src, "host set d user a@b").unwrap_err();
        assert!(e.contains("user: bad login name"), "{e}");
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(&f, &set).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let out = host_list(&c);
        let users: Vec<&str> = out
            .lines()
            .skip(1)
            .map(|l| l.split_whitespace().nth(2).unwrap())
            .collect();
        assert_eq!(users, ["svc", "me"], "{out}");
    }

    /// acs-fbes: `reachability_tcp`, global and per alias, is what the
    /// CHECK column says of the checked hosts — the alias's own value over
    /// the global one.
    #[test]
    fn reachability_tcp_is_global_and_per_alias_and_listed() {
        let set = apply("", "host set lab reachability_tcp true").unwrap();
        assert_eq!(set, "aliases:\n  lab:\n    reachability_tcp: true\n");
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        let yaml = "reachability_tcp: false\naliases:\n  lab:\n    reachability_tcp: true\n    hosts: [{host: lab1}, {host: lab2, reachability_check: false}]\n  nas: [{host: nas.lan}]\n";
        std::fs::write(&f, yaml).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        assert!(c.reachability_tcp_for(c.alias("lab").unwrap()).value);
        assert!(!c.reachability_tcp_for(c.alias("nas").unwrap()).value);
        let out = host_list(&c);
        let check: Vec<&str> = out
            .lines()
            .skip(1)
            .map(|l| l.split_whitespace().nth(3).unwrap())
            .collect();
        assert_eq!(check, ["tcp", "none", "ping"], "{out}");
    }

    /// acs-s9hl: `tunnel_via` is set like any alias setting, refused for a
    /// name no alias could have, and a tunnelled alias's hosts are listed
    /// as reached through it, never pinged. (The merged file's check —
    /// no such alias, a cycle — is tests/config_cmd.rs.)
    #[test]
    fn tunnel_via_is_set_checked_and_listed() {
        let yaml = "aliases:\n  g: [{host: g.lan}]\n  f: [{host: f.local}]\n";
        let set = apply(yaml, "host set f tunnel_via g").unwrap();
        assert!(set.contains("  f:\n    tunnel_via: g\n    hosts:"), "{set}");
        let e = apply(yaml, "host set f tunnel_via a@b").unwrap_err();
        assert!(e.contains("bad alias name 'a@b'"), "{e}");
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(&f, &set).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let out = host_list(&c);
        let check: Vec<&str> = out
            .lines()
            .skip(1)
            .map(|l| l.split_whitespace().nth(3).unwrap())
            .collect();
        assert_eq!(check, ["ping", "via:g"], "{out}");
    }

    /// acs-odd: `local_forwards` is a list, so it is set, read and written
    /// back in the comma-separated form one argument can hold, and shown as
    /// a one-line YAML list. `none` is the empty list, both ways.
    #[test]
    fn local_forwards_are_set_checked_and_written_one_way() {
        // Globally and on an alias, one forward or several.
        assert_eq!(
            apply("", "set local_forwards 8080:localhost:80").unwrap(),
            "local_forwards: [8080:localhost:80]\n"
        );
        assert_eq!(
            apply(
                "",
                "set local_forwards 8080:localhost:80,5432:db.internal:5432"
            )
            .unwrap(),
            "local_forwards: [8080:localhost:80, 5432:db.internal:5432]\n"
        );
        assert_eq!(
            apply(
                "aliases:\n  d:\n    - host: a\n",
                "host set d local_forwards 5432:db:5432"
            )
            .unwrap(),
            "aliases:\n  d:\n    local_forwards: [5432:db:5432]\n    hosts:\n      - host: a\n"
        );
        // `none` is how an alias says it forwards nothing over the global
        // setting; it reads back as the empty list rather than as unset.
        let out = apply(
            "aliases:\n  d:\n    - host: a\n",
            "host set d local_forwards none",
        )
        .unwrap();
        assert_eq!(
            out,
            "aliases:\n  d:\n    local_forwards: none\n    hosts:\n      - host: a\n"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut c = Config::default();
        c.apply(Path::new("x"), &doc.root).unwrap();
        let set = c.hosts[0].local_forwards.as_ref().unwrap();
        assert!(set.value.is_empty(), "{set:?}");
        assert!(c.local_forwards_for(Some("d")).value.is_empty());

        // A bad spec is refused by `set`, by the checker `-L` uses, so a
        // file acs would refuse is never written.
        let e = apply("", "set local_forwards 8080:localhost").unwrap_err();
        assert!(e.contains("local_forwards: bad -L '8080:localhost'"), "{e}");
        let e = apply(
            "aliases:\n  d:\n    - host: a\n",
            "host set d local_forwards nope",
        )
        .unwrap_err();
        assert!(e.contains("bad -L 'nope'"), "{e}");

        // `set` reports, and `get` prints, what `set` takes back.
        let mut doc = yaml::parse("").unwrap();
        assert_eq!(
            edit(
                &mut doc,
                &cmd("set local_forwards 8080:localhost:80,5432:db:5432")
            )
            .unwrap(),
            "set local_forwards to 8080:localhost:80,5432:db:5432"
        );
        let mut doc = yaml::parse("").unwrap();
        assert_eq!(
            edit(&mut doc, &cmd("set local_forwards none")).unwrap(),
            "set local_forwards to none"
        );
        assert_eq!(
            value_text(&typed("local_forwards", "none").unwrap()),
            "none"
        );

        // And it is unset like any other top-level setting.
        assert_eq!(
            apply(
                "local_forwards: [8080:localhost:80]\n",
                "unset local_forwards"
            )
            .unwrap(),
            ""
        );
    }

    /// acs-odd: `show` prints the setting globally and per alias, with its
    /// origin, and what it prints reads back as the same configuration.
    #[test]
    fn show_has_local_forwards_globally_and_per_alias() {
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&g, "local_forwards: [8080:localhost:80]\n").unwrap();
        std::fs::write(
            &l,
            "aliases:\n  d:\n    local_forwards: 5432:db:5432\n    hosts:\n      - host: a\n  \
             e:\n    local_forwards: none\n    hosts:\n      - host: b\n",
        )
        .unwrap();
        let files = [g.clone(), l.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(
            out.contains(&format!(
                "local_forwards: [8080:localhost:80] # {}:1\n",
                g.display()
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "    local_forwards: [5432:db:5432] # {}:3\n",
                l.display()
            )),
            "{out}"
        );
        assert!(
            out.contains(&format!("    local_forwards: none # {}:7\n", l.display())),
            "{out}"
        );
        // The default prints too, and reads back as no forward.
        let empty = show(&Config::default(), &files);
        assert!(
            empty.contains("local_forwards: none # default\n"),
            "{empty}"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut again = Config::default();
        again.apply(Path::new("x"), &doc.root).unwrap();
        assert_eq!(again.local_forwards.value, ["8080:localhost:80"]);
        assert_eq!(again.local_forwards_for(Some("d")).value, ["5432:db:5432"]);
        assert!(again.local_forwards_for(Some("e")).value.is_empty());
    }

    #[test]
    fn show_comments_every_value_with_its_origin() {
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&l, "aliases:\n  d:\n    - host: a\n      user: me\n").unwrap();
        let files = [g, l.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(out.contains("g.yaml (not found)\n"), "{out}");
        assert!(out.contains("install_on_remote: true # default\n"), "{out}");
        assert!(
            out.contains(&format!(
                "    - host: a # {}:3\n      user: me\n",
                l.display()
            )),
            "{out}"
        );
        // What show prints is itself a valid configuration.
        let doc = yaml::parse(&out).unwrap();
        Config::default().apply(Path::new("x"), &doc.root).unwrap();
    }

    #[test]
    fn show_writes_an_alias_with_a_key_as_a_mapping() {
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&g, "aliases:\n  d:\n    identity_file: /etc/k\n    hosts:\n      - host: a\n        identity_file: ~/.ssh/a\n").unwrap();
        std::fs::write(&l, "aliases:\n  d:\n    identity_file: ~/.ssh/d\n").unwrap();
        let files = [g.clone(), l.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(
            out.contains(&format!(
                "  d:\n    identity_file: ~/.ssh/d # {}:3\n    hosts:\n      - host: a # {}:5\n        identity_file: ~/.ssh/a\n",
                l.display(),
                g.display()
            )),
            "{out}"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut again = Config::default();
        again.apply(Path::new("x"), &doc.root).unwrap();
        assert_eq!(
            again.hosts[0].identity_file.as_ref().unwrap().value,
            "~/.ssh/d"
        );
    }

    #[test]
    fn show_has_redraw_on_reconnect_globally_and_per_alias() {
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&g, "redraw_on_reconnect: false\n").unwrap();
        std::fs::write(
            &l,
            "aliases:\n  d:\n    redraw_on_reconnect: true\n    hosts:\n      - host: a\n  e:\n    - host: b\n",
        )
        .unwrap();
        let files = [g.clone(), l.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(
            out.contains(&format!("redraw_on_reconnect: false # {}:1\n", g.display())),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "  d:\n    redraw_on_reconnect: true # {}:3\n    hosts:\n      - host: a # {}:5\n  e:\n    - host: b # {}:7\n",
                l.display(),
                l.display(),
                l.display()
            )),
            "{out}"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut again = Config::default();
        again.apply(Path::new("x"), &doc.root).unwrap();
        assert!(
            again
                .alias("d")
                .unwrap()
                .redraw_on_reconnect
                .as_ref()
                .unwrap()
                .value
        );
        assert!(!again.redraw_on_reconnect.value);
    }

    #[test]
    fn reachability_timeout_is_set_checked_and_written_one_way() {
        assert_eq!(
            apply("", "set reachability_timeout 0.25").unwrap(),
            "reachability_timeout: 250ms\n"
        );
        assert_eq!(
            apply(
                "reachability_timeout: 250ms # quick\n",
                "set reachability_timeout 2000ms"
            )
            .unwrap(),
            "reachability_timeout: 2s # quick\n"
        );
        let e = apply("", "set reachability_timeout soon").unwrap_err();
        assert_eq!(
            e,
            "reachability_timeout: expected a duration such as 500ms or 2s, found 'soon'"
        );
        let e = apply("", "set reachability_timeout 2m").unwrap_err();
        assert!(e.contains("expected a duration"), "{e}");
        assert_eq!(
            apply(
                "reachability_timeout: 1s\ncommand_bell: false\n",
                "unset reachability_timeout"
            )
            .unwrap(),
            "command_bell: false\n"
        );
        let mut doc = yaml::parse("").unwrap();
        assert_eq!(
            edit(&mut doc, &cmd("set reachability_timeout 1.5s")).unwrap(),
            "set reachability_timeout to 1500ms"
        );
        let e = apply("", "set nope 1").unwrap_err();
        assert!(
            e.contains("(settings: install_on_remote, update_check, command_bell, redraw_on_reconnect, reachability_timeout, reachability_tcp, persist, reachability_interval, prefer_local_network, local_forwards, title_prefix)"),
            "{e}"
        );
    }

    /// acs-txt: persist and reachability_interval, globally, per alias and
    /// (persist) per host entry, typed.
    #[test]
    fn persist_and_reachability_interval_are_set_checked_and_shown() {
        assert_eq!(apply("", "set persist TRUE").unwrap(), "persist: true\n");
        assert_eq!(
            apply("", "set reachability_interval 0.5").unwrap(),
            "reachability_interval: 500ms\n"
        );
        let e = apply("", "set reachability_interval 10ms").unwrap_err();
        assert!(e.contains("at least 100ms"), "{e}");
        let src = "aliases:\n  d:\n    - host: a\n";
        let set = apply(src, "host set d persist true").unwrap();
        let set = apply(&set, "host set d reachability_interval 30s").unwrap();
        assert_eq!(
            set,
            "aliases:\n  d:\n    reachability_interval: 30s\n    persist: true\n    hosts:\n      - host: a\n"
        );
        assert_eq!(
            apply(src, "host add d b --persist").unwrap(),
            "aliases:\n  d:\n    - host: a\n    - host: b\n      persist: true\n"
        );
        // Shown with the rest, and read back the same.
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("l.yaml");
        std::fs::write(&f, &set).unwrap();
        let files = [dir.path().join("none.yaml"), f.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(out.contains("persist: false # default\n"), "{out}");
        assert!(
            out.contains("reachability_interval: 5s # default\n"),
            "{out}"
        );
        assert!(out.contains("    persist: true # "), "{out}");
        assert!(out.contains("    reachability_interval: 30s # "), "{out}");
        let (n, _) = scalar(&c, "reachability_interval").unwrap();
        assert_eq!(text(&n), "5s");
    }

    /// acs-o96: `prefer` on a host entry: added with --prefer, read back,
    /// validated, and `host list` shows the hosts in the order they are
    /// tried, preferred first.
    #[test]
    fn prefer_is_added_validated_and_listed_in_trial_order() {
        let src = "aliases:\n  d:\n    - host: a\n";
        let added = apply(src, "host add d b --prefer").unwrap();
        assert_eq!(
            added,
            "aliases:\n  d:\n    - host: a\n    - host: b\n      prefer: true\n"
        );
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("l.yaml");
        std::fs::write(&f, &added).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let entries = &c.alias("d").unwrap().entries;
        assert_eq!((entries[0].prefer, entries[1].prefer), (false, true));
        let lines: Vec<String> = host_list(&c).lines().map(String::from).collect();
        assert!(
            lines[1].starts_with("d      b     -     ping prefer"),
            "{lines:?}"
        );
        assert!(
            lines[2].starts_with("d      a     -     ping "),
            "{lines:?}"
        );
        std::fs::write(&f, "aliases:\n  d:\n    - host: a\n      prefer: yes\n").unwrap();
        let e = Config::load_files(&[f]).unwrap_err();
        assert!(
            e.contains("prefer: expected true or false, found 'yes' (line 4)"),
            "{e}"
        );
    }

    /// acs-sia: prefer_local_network, global and per alias, typed and shown.
    #[test]
    fn prefer_local_network_is_global_and_per_alias() {
        assert_eq!(
            apply("", "set prefer_local_network true").unwrap(),
            "prefer_local_network: true\n"
        );
        let e = apply("", "set prefer_local_network maybe").unwrap_err();
        assert!(e.contains("true or false"), "{e}");
        let set = apply(
            "aliases:\n  d:\n    - host: a\n",
            "host set d prefer_local_network true",
        )
        .unwrap();
        assert_eq!(
            set,
            "aliases:\n  d:\n    prefer_local_network: true\n    hosts:\n      - host: a\n"
        );
        let dir = crate::testutil::TempDir::new();
        let f = dir.path().join("l.yaml");
        std::fs::write(&f, format!("prefer_local_network: false\n{set}")).unwrap();
        let c = Config::load_files(std::slice::from_ref(&f)).unwrap();
        let d = c.alias("d").unwrap();
        assert!(c.prefer_local_network_for(d).value);
        assert!(!c.prefer_local_network.value);
        let out = show(&c, &[dir.path().join("none.yaml"), f]);
        assert!(out.contains("prefer_local_network: false # "), "{out}");
        assert!(out.contains("    prefer_local_network: true # "), "{out}");
    }

    #[test]
    fn host_set_reachability_timeout_on_an_alias() {
        let src = "aliases:\n  d:\n    - host: a\n";
        let set = apply(src, "host set d reachability_timeout 100ms").unwrap();
        assert_eq!(
            set,
            "aliases:\n  d:\n    reachability_timeout: 100ms\n    hosts:\n      - host: a\n"
        );
        let e = apply(src, "host set d reachability_timeout 0").unwrap_err();
        assert!(e.contains("reachability_timeout: '0' is too short"), "{e}");
        assert_eq!(
            apply(&set, "host unset d reachability_timeout").unwrap(),
            src
        );
    }

    #[test]
    fn show_and_get_have_reachability_timeout() {
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&g, "").unwrap();
        std::fs::write(
            &l,
            "aliases:\n  d:\n    reachability_timeout: 1.5\n    hosts:\n      - host: a\n",
        )
        .unwrap();
        let files = [g.clone(), l.clone()];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(
            out.contains("reachability_timeout: 500ms # default\n"),
            "{out}"
        );
        assert!(
            out.contains(&format!(
                "  d:\n    reachability_timeout: 1500ms # {}:3\n    hosts:\n",
                l.display()
            )),
            "{out}"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut again = Config::default();
        again.apply(Path::new("x"), &doc.root).unwrap();
        assert_eq!(
            again
                .alias("d")
                .unwrap()
                .reachability_timeout
                .as_ref()
                .unwrap()
                .value,
            std::time::Duration::from_millis(1500)
        );
        let (n, origin) = scalar(&c, "reachability_timeout").unwrap();
        assert_eq!((text(&n), origin), ("500ms", None));
    }

    /// acs-9yv: `local_networks` on a host entry — added, shown and read
    /// back — and gone from the global and per-alias settings.
    #[test]
    fn local_networks_is_added_to_a_host_and_shown_as_a_list() {
        // Written masked, whatever address of the network was given.
        assert_eq!(
            apply(
                "",
                "host add devbox devbox.lan --local-networks 172.16.8.2/16,fd00::/48"
            )
            .unwrap(),
            "aliases:\n  devbox:\n    - host: devbox.lan\n      \
             local_networks: [172.16.0.0/16, fd00::/48]\n"
        );
        // It is no longer a setting of its own, globally or on an alias:
        // `set` and `host set` say so rather than writing it.
        let e = edit(
            &mut yaml::parse("").unwrap(),
            &Cmd::Set("local_networks".into(), "172.16.0.0/16".into()),
        )
        .unwrap_err();
        assert!(
            e.contains("unknown setting 'local_networks'") && e.contains("acs config host add"),
            "{e}"
        );
        // show names the entry's origin, and what show wrote reads back the
        // same.
        let dir = crate::testutil::TempDir::new();
        let g = dir.path().join("g.yaml");
        let l = dir.path().join("l.yaml");
        std::fs::write(&g, "").unwrap();
        std::fs::write(
            &l,
            "aliases:\n  devbox:\n    - host: devbox.example.com\n    \
             - host: devbox.lan\n      local_networks: [172.16.0.0/16, fd00::/48]\n",
        )
        .unwrap();
        let files = [g, l];
        let c = Config::load_files(&files).unwrap();
        let out = show(&c, &files);
        assert!(
            out.contains("      local_networks: [172.16.0.0/16, fd00::/48]\n"),
            "{out}"
        );
        let doc = yaml::parse(&out).unwrap();
        let mut again = Config::default();
        again.apply(Path::new("x"), &doc.root).unwrap();
        let nets = |c: &Config| {
            c.alias("devbox")
                .unwrap()
                .entries
                .iter()
                .map(|e| e.local_networks.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(nets(&again), nets(&c));
        assert!(nets(&c)[0].is_empty());
        assert_eq!(nets(&c)[1].len(), 2);
    }
}
