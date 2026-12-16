//! The client's configuration file (DESIGN §7.2): YAML at
//! `/etc/acs/config.yaml` (global), then `$XDG_CONFIG_HOME/acs/config.yaml`
//! (local, default `~/.config/acs/config.yaml`), each followed by its
//! `config.local.yaml` sibling, for settings that belong to one machine
//! rather than a shared or synced `config.yaml` (acs-o3v6). Any may be
//! missing.
//!
//! Merging, file by file in that order: a setting in a later file replaces
//! an earlier one (an alias's own settings too); mappings (`aliases`) merge
//! key by key; lists (an alias's hosts) concatenate, earlier entries first.
//! An empty value (`key:`) sets nothing.
//!
//! Only the local client reads it; the remote roles never do.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::knock::Knock;
use crate::netmatch::LocalNet;
use crate::yaml::{self, Node, Value};

/// Where a value came from: a file and line, for `acs config show` and error
/// messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Origin {
    pub file: PathBuf,
    pub line: usize,
}

impl std::fmt::Display for Origin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.file.display())?;
        // Line 0 is a value an edit added, not yet in the file (acs-5mmu).
        if self.line > 0 {
            write!(f, ":{}", self.line)?;
        }
        Ok(())
    }
}

/// ` (line N)` after a message about a node, or nothing for one an edit
/// added (acs-5mmu).
fn on_line(line: usize) -> String {
    if line == 0 {
        String::new()
    } else {
        format!(" (line {line})")
    }
}

/// A setting and where it was set; `origin` is `None` for the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting<T> {
    pub value: T,
    pub origin: Option<Origin>,
}

impl<T> Setting<T> {
    fn default(value: T) -> Setting<T> {
        Setting {
            value,
            origin: None,
        }
    }
}

/// One way to reach an alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntry {
    pub host: String,
    /// Login name; `None` lets `~/.ssh/config` decide.
    pub user: Option<String>,
    /// Ping the host once before using it (default true).
    pub reachability_check: bool,
    /// Chosen over the alias's other hosts when several answer (DESIGN
    /// §7.3); among the preferred, and among the rest, order decides.
    pub prefer: bool,
    /// The ssh key for this host (`-i`); `None` leaves it to the alias.
    pub identity_file: Option<Setting<String>>,
    /// Keep waiting for the host when it is lost (DESIGN §5.3); `None`
    /// leaves it to the alias.
    pub persist: Option<Setting<bool>>,
    /// Networks that make this entry the local one (acs-9yv): it is ranked
    /// first when one of **this machine's own** addresses is on one of
    /// them. Empty for none.
    pub local_networks: Vec<LocalNet>,
    /// The host's knock (KNOCK_DESIGN §6.1): `None` leaves it to the
    /// alias, a value of `None` is `knock: none` and drops the alias's.
    pub knock: Option<Setting<Option<Knock>>>,
    /// The window-title prefix for this host (acs-1ncw); `None` leaves it
    /// to the alias.
    pub title_prefix: Option<Setting<String>>,
    pub origin: Origin,
    /// The `-J` jump chain this entry is reached through (acs-s9hl): set
    /// only by [`crate::alias::resolve`] on the entry it chooses for an
    /// alias with `tunnel_via`, never read from a file.
    pub jump: Option<String>,
}

impl HostEntry {
    /// The ssh destination: `user@host`, or `host`.
    pub fn destination(&self) -> String {
        match &self.user {
            Some(u) => format!("{u}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

/// An alias (DESIGN §7.3): its entries in the order they are tried, and
/// what they share. Its own settings are rows of [`SETTINGS`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Alias {
    pub name: String,
    pub entries: Vec<HostEntry>,
    /// The ssh key of every entry that names none itself.
    pub identity_file: Option<Setting<String>>,
    /// The login name of every entry that names none itself.
    pub user: Option<Setting<String>>,
    /// Send Ctrl-L after reconnecting; `None` leaves it to the global
    /// setting.
    pub redraw_on_reconnect: Option<Setting<bool>>,
    /// How long to wait for the hosts' pings; `None` leaves it to the
    /// global setting.
    pub reachability_timeout: Option<Setting<Duration>>,
    /// Check the hosts by connecting to their ssh port rather than pinging
    /// them (acs-fbes); `None` leaves it to the global setting.
    pub reachability_tcp: Option<Setting<bool>>,
    /// Keep waiting for a lost host; `None` leaves it to the global
    /// setting.
    pub persist: Option<Setting<bool>>,
    /// Try first the hosts on a network this machine is on; `None` leaves
    /// it to the global setting.
    pub prefer_local_network: Option<Setting<bool>>,
    /// How often to ping a lost host while waiting; `None` leaves it to the
    /// global setting.
    pub reachability_interval: Option<Setting<Duration>>,
    /// The `-L` specs every session to this alias forwards (acs-odd); `None`
    /// leaves it to the global setting, an empty list (`none`) forwards
    /// nothing whatever the global setting says.
    pub local_forwards: Option<Setting<Vec<String>>>,
    /// The knock of every entry that sets none itself (KNOCK_DESIGN §6.1);
    /// `None` for no knock, a value of `None` for `knock: none`, which a
    /// local file sets over a global file's knock.
    pub knock: Option<Setting<Option<Knock>>>,
    /// The alias whose chosen host this alias's hosts are reached through,
    /// as ssh's `-J` (acs-s9hl, DESIGN §7.3); `None` dials them directly.
    pub tunnel_via: Option<Setting<String>>,
    /// The window-title prefix of every entry that sets none itself
    /// (acs-1ncw); `None` leaves it to the global setting.
    pub title_prefix: Option<Setting<String>>,
    /// Where the alias is first defined.
    pub origin: Origin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Install acs on a remote that lacks it (default true).
    pub install_on_remote: Setting<bool>,
    /// Check GitHub once a week for a newer release (default true).
    pub update_check: Setting<bool>,
    /// Ring the terminal bell when command mode arms (default true).
    pub command_bell: Setting<bool>,
    /// Send Ctrl-L to the program after reconnecting to a session that was
    /// already there (default true; DESIGN §5.2).
    pub redraw_on_reconnect: Setting<bool>,
    /// How long an alias's hosts have to answer a ping (default 0.5 s;
    /// DESIGN §7.3).
    pub reachability_timeout: Setting<Duration>,
    /// Check an alias's hosts by connecting to their ssh port rather than
    /// pinging them (default false; acs-fbes, DESIGN §7.3).
    pub reachability_tcp: Setting<bool>,
    /// Keep waiting for a lost host, dialling once it answers a ping
    /// (default false; DESIGN §5.3).
    pub persist: Setting<bool>,
    /// Try an alias's hosts on a network this machine is on first (default
    /// false; DESIGN §7.3).
    pub prefer_local_network: Setting<bool>,
    /// How often a lost host is pinged while waiting (default 5 s).
    pub reachability_interval: Setting<Duration>,
    /// The `-L` specs every session forwards (acs-odd, DESIGN §7.1); empty
    /// by default. They join the ones given on the command line.
    pub local_forwards: Setting<Vec<String>>,
    /// What every window title the program sets starts with (acs-1ncw,
    /// DESIGN §5.4), placeholders and all; [`NO_TITLE_PREFIX`] (the
    /// default) for none.
    pub title_prefix: Setting<String>,
    /// Aliases in the order first defined, each with its hosts in order.
    pub hosts: Vec<Alias>,
    /// The files that were read, global first.
    pub files: Vec<PathBuf>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            install_on_remote: Setting::default(true),
            update_check: Setting::default(true),
            command_bell: Setting::default(true),
            redraw_on_reconnect: Setting::default(true),
            reachability_timeout: Setting::default(DEFAULT_REACHABILITY_TIMEOUT),
            reachability_tcp: Setting::default(false),
            persist: Setting::default(false),
            prefer_local_network: Setting::default(false),
            reachability_interval: Setting::default(DEFAULT_REACHABILITY_INTERVAL),
            local_forwards: Setting::default(Vec::new()),
            title_prefix: Setting::default(NO_TITLE_PREFIX.to_string()),
            hosts: Vec::new(),
            files: Vec::new(),
        }
    }
}

/// What a setting holds, and so how a file, `acs config set` and `acs
/// config show` spell it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `true` or `false`.
    Bool,
    /// A duration within these bounds: see [`parse_duration`].
    Duration { min: Duration, max: Duration },
    /// `-L` forwards: see [`parse_forwards`].
    Forwards,
    /// A file path, kept as written.
    Path,
    /// A login name, held as a [`Val::Path`]: see [`name_value`].
    Name,
    /// An alias's name, held as a [`Val::Path`]: see [`validate_alias`].
    Alias,
    /// A window-title prefix, held as a [`Val::Path`]: see
    /// [`parse_title_prefix`].
    Title,
}

/// A setting's value, of whichever [`Kind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Val {
    Bool(bool),
    Duration(Duration),
    Forwards(Vec<String>),
    Path(String),
}

/// A type a setting is stored as.
pub trait Kinded: Sized {
    fn val(&self) -> Val;
    /// `v` as this type; the table gives each field the kind of its type.
    fn of(v: Val) -> Self;
}

macro_rules! kinded {
    ($t:ty, $v:ident, $own:expr) => {
        impl Kinded for $t {
            fn val(&self) -> Val {
                Val::$v($own(self))
            }
            fn of(v: Val) -> $t {
                match v {
                    Val::$v(x) => x,
                    _ => unreachable!("a setting of another kind"),
                }
            }
        }
    };
}
kinded!(bool, Bool, |b: &bool| *b);
kinded!(Duration, Duration, |d: &Duration| *d);
kinded!(Vec<String>, Forwards, Vec::clone);
kinded!(String, Path, String::clone);

/// Where a setting is kept: always set (a top-level one, defaulted) or
/// maybe (an alias's own).
pub trait Slot {
    /// The value and where it is from; `None` when not set.
    fn get(&self) -> Option<(Val, Option<Origin>)>;
    fn set(&mut self, value: Val, origin: Option<Origin>);
}

impl<T: Kinded> Slot for Setting<T> {
    fn get(&self) -> Option<(Val, Option<Origin>)> {
        Some((self.value.val(), self.origin.clone()))
    }
    fn set(&mut self, value: Val, origin: Option<Origin>) {
        *self = Setting {
            value: T::of(value),
            origin,
        }
    }
}

impl<T: Kinded> Slot for Option<Setting<T>> {
    fn get(&self) -> Option<(Val, Option<Origin>)> {
        self.as_ref()?.get()
    }
    fn set(&mut self, value: Val, origin: Option<Origin>) {
        *self = Some(Setting {
            value: T::of(value),
            origin,
        })
    }
}

/// A setting's field in a [`Config`] or an [`Alias`].
pub struct Field<T> {
    pub get: fn(&T) -> &dyn Slot,
    pub get_mut: fn(&mut T) -> &mut dyn Slot,
}

/// One row of [`SETTINGS`].
pub struct Def {
    pub key: &'static str,
    pub kind: Kind,
    /// The top-level setting, if it is one.
    pub global: Option<Field<Config>>,
    /// The alias's own setting (over the top-level one), if an alias has
    /// one.
    pub alias: Option<Field<Alias>>,
}

macro_rules! field {
    ($f:ident) => {
        Some(Field {
            get: |s| &s.$f,
            get_mut: |s| &mut s.$f,
        })
    };
}

/// Every setting of the file but the aliases' hosts, in the order messages
/// list them: what reads a file, `acs config get|set|unset|show` and `acs
/// config host set|unset` all go by this table (DESIGN §7.2, §7.4). A new
/// setting is a row here, its field in [`Config`] and/or [`Alias`] (with
/// its default in `Config::default`), and its line in `config_cmd::USAGE`.
pub const SETTINGS: &[Def] = &[
    Def {
        key: "identity_file",
        kind: Kind::Path,
        global: None,
        alias: field!(identity_file),
    },
    Def {
        key: "user",
        kind: Kind::Name,
        global: None,
        alias: field!(user),
    },
    Def {
        key: "install_on_remote",
        kind: Kind::Bool,
        global: field!(install_on_remote),
        alias: None,
    },
    Def {
        key: "update_check",
        kind: Kind::Bool,
        global: field!(update_check),
        alias: None,
    },
    Def {
        key: "command_bell",
        kind: Kind::Bool,
        global: field!(command_bell),
        alias: None,
    },
    Def {
        key: "redraw_on_reconnect",
        kind: Kind::Bool,
        global: field!(redraw_on_reconnect),
        alias: field!(redraw_on_reconnect),
    },
    Def {
        key: "reachability_timeout",
        kind: Kind::Duration {
            min: MIN_REACHABILITY_TIMEOUT,
            max: MAX_REACHABILITY_TIMEOUT,
        },
        global: field!(reachability_timeout),
        alias: field!(reachability_timeout),
    },
    Def {
        key: "reachability_tcp",
        kind: Kind::Bool,
        global: field!(reachability_tcp),
        alias: field!(reachability_tcp),
    },
    Def {
        key: "persist",
        kind: Kind::Bool,
        global: field!(persist),
        alias: field!(persist),
    },
    Def {
        key: "reachability_interval",
        kind: Kind::Duration {
            min: MIN_REACHABILITY_INTERVAL,
            max: MAX_REACHABILITY_INTERVAL,
        },
        global: field!(reachability_interval),
        alias: field!(reachability_interval),
    },
    Def {
        key: "prefer_local_network",
        kind: Kind::Bool,
        global: field!(prefer_local_network),
        alias: field!(prefer_local_network),
    },
    // Checked when the file is read, once, rather than by ssh on every
    // dial (acs-odd, DESIGN §7.1): a bad spec is a configuration error
    // naming its line, not ssh stderr mid-reconnect.
    Def {
        key: "local_forwards",
        kind: Kind::Forwards,
        global: field!(local_forwards),
        alias: field!(local_forwards),
    },
    // Which alias it names is checked once every file is read
    // ([`Config::check`]): another file may define it.
    Def {
        key: "tunnel_via",
        kind: Kind::Alias,
        global: None,
        alias: field!(tunnel_via),
    },
    // On a host entry too (`HOST_KEYS`), over the alias's (acs-1ncw).
    Def {
        key: "title_prefix",
        kind: Kind::Title,
        global: field!(title_prefix),
        alias: field!(title_prefix),
    },
];

/// The row of setting `key`.
pub fn setting(key: &str) -> Option<&'static Def> {
    SETTINGS.iter().find(|d| d.key == key)
}

/// The top-level settings, in order.
pub fn globals() -> impl Iterator<Item = &'static Def> {
    SETTINGS.iter().filter(|d| d.global.is_some())
}

/// The settings an alias has of its own, in order.
pub fn alias_settings() -> impl Iterator<Item = &'static Def> {
    SETTINGS.iter().filter(|d| d.alias.is_some())
}

/// `defs`' keys then `last`, joined for a message.
pub fn key_list(defs: impl Iterator<Item = &'static Def>, last: &str) -> String {
    let mut keys: Vec<&str> = defs.map(|d| d.key).collect();
    keys.extend(Some(last).filter(|l| !l.is_empty()));
    keys.join(", ")
}

impl Def {
    /// This setting's value in a file.
    pub fn read(&self, n: &Node) -> Result<Val, String> {
        match self.kind {
            Kind::Bool => bool_value(n).map(Val::Bool),
            Kind::Duration { min, max } => duration_value(n, min, max).map(Val::Duration),
            Kind::Forwards => forwards_value(n).map(Val::Forwards),
            Kind::Path => path_value(n).map(Val::Path),
            Kind::Name => name_value(n).map(Val::Path),
            Kind::Alias => string_value(n)
                .and_then(|a| validate_alias(&a).map(|()| a))
                .map(Val::Path),
            Kind::Title => string_value(n)
                .and_then(|t| parse_title_prefix(&t))
                .map(Val::Path),
        }
    }
}

/// Every key of a host entry.
pub const HOST_KEYS: &[&str] = &[
    "host",
    "user",
    "reachability_check",
    "identity_file",
    "persist",
    "prefer",
    "local_networks",
    "knock",
    "title_prefix",
];

/// The key of a host's knock, on an entry and on an alias (KNOCK_DESIGN
/// §6.1). Not a row of [`SETTINGS`]: it has no top-level form.
pub const KNOCK: &str = "knock";

/// The value that spells "no forward at all" wherever a `local_forwards` is
/// taken — in a file, in `acs config set`, and as `-L none` on the command
/// line. A forward spec can never be this word, so nothing is shadowed.
pub const NO_FORWARDS: &str = "none";

/// The `title_prefix` that sets none (acs-1ncw): the default, and how an
/// alias or a host turns off one set higher up.
pub const NO_TITLE_PREFIX: &str = "none";

/// The placeholders a `title_prefix` may hold (acs-1ncw).
pub const TITLE_PLACEHOLDERS: &[&str] = &["alias", "host", "user", "session"];

/// A `title_prefix` as a file and `acs config set` take it: not empty (that
/// is `none`), no control character — the prefix goes inside the
/// program's own title sequence, which one would end — and no `{…}` but
/// [`TITLE_PLACEHOLDERS`].
pub fn parse_title_prefix(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err(format!(
            "expected a prefix, or {NO_TITLE_PREFIX} for none, found an empty string"
        ));
    }
    if text.chars().any(char::is_control) {
        return Err("a title prefix cannot hold a control character".into());
    }
    let mut rest = text;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let name = after.find('}').map(|close| &after[..close]);
        match name {
            Some(n) if TITLE_PLACEHOLDERS.contains(&n) => rest = &after[n.len() + 1..],
            _ => {
                // An unclosed one is shown as it is written.
                let shown = name.map_or(after.to_string(), |n| format!("{n}}}"));
                return Err(format!(
                    "unknown placeholder '{{{shown}' (placeholders: {})",
                    TITLE_PLACEHOLDERS
                        .iter()
                        .map(|p| format!("{{{p}}}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                ));
            }
        }
    }
    Ok(text.to_string())
}

/// `reachability_timeout` when nothing sets it.
pub const DEFAULT_REACHABILITY_TIMEOUT: Duration = Duration::from_millis(500);

/// The shortest `reachability_timeout`.
pub const MIN_REACHABILITY_TIMEOUT: Duration = Duration::from_millis(1);

/// The longest `reachability_timeout`: a minute is already far past any
/// ping worth waiting for.
pub const MAX_REACHABILITY_TIMEOUT: Duration = Duration::from_secs(60);

/// `reachability_interval` when nothing sets it.
pub const DEFAULT_REACHABILITY_INTERVAL: Duration = Duration::from_secs(5);

/// The bounds of `reachability_interval`: often enough to notice a host
/// within the hour, not so often that the pings flood it.
pub const MIN_REACHABILITY_INTERVAL: Duration = Duration::from_millis(100);
pub const MAX_REACHABILITY_INTERVAL: Duration = Duration::from_secs(3600);

/// The global file: `/etc/acs/config.yaml` (`ACS_GLOBAL_CONFIG` overrides it,
/// for packagers and tests).
pub fn global_path() -> PathBuf {
    crate::sys::env_nonempty("ACS_GLOBAL_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/etc/acs/config.yaml"))
}

/// The local file: `$XDG_CONFIG_HOME/acs/config.yaml`, or
/// `~/.config/acs/config.yaml` when that is unset or relative (as the XDG
/// Base Directory spec says). `None` when neither gives an absolute
/// directory (no `XDG_CONFIG_HOME` and `HOME` unset, empty or relative):
/// a path joined onto nothing would name a different file in every working
/// directory (acs-36l0).
pub fn local_file() -> Option<PathBuf> {
    let absolute = |var| {
        std::env::var_os(var)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    absolute("XDG_CONFIG_HOME")
        .or_else(|| absolute("HOME").map(|h| h.join(".config")))
        .map(|base| base.join("acs/config.yaml"))
}

/// The local file as a message names it: [`local_file`], or
/// `~/.config/acs/config.yaml` when there is no home to put it in. For
/// messages only — never read or written.
pub fn local_path() -> PathBuf {
    local_file().unwrap_or_else(|| PathBuf::from("~/.config/acs/config.yaml"))
}

/// The overlay read right after `file`: `config.yaml` → `config.local.yaml`
/// in the same directory (`global.yaml` → `global.local.yaml` for an
/// `ACS_GLOBAL_CONFIG` of another name).
pub fn overlay(file: &Path) -> PathBuf {
    let name = match (file.file_stem(), file.extension()) {
        (Some(stem), Some(ext)) => {
            format!("{}.local.{}", stem.to_string_lossy(), ext.to_string_lossy())
        }
        _ => format!(
            "{}.local",
            file.file_name().unwrap_or_default().to_string_lossy()
        ),
    };
    file.with_file_name(name)
}

/// Every file the client reads, in order: the global file and its overlay,
/// then the local file and its overlay. With no home there is no local file
/// to read: just the global pair.
pub fn files() -> Vec<PathBuf> {
    std::iter::once(global_path())
        .chain(local_file())
        .flat_map(|f| [overlay(&f), f].into_iter().rev())
        .collect()
}

/// Read a file into a document; `Ok(None)` if it does not exist.
pub fn read_doc(path: &Path) -> Result<Option<yaml::Document>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    yaml::parse(&text)
        .map(Some)
        .map_err(|e| format!("{}:{}: {}", path.display(), e.line, e.msg))
}

impl Config {
    /// The global then the local file, each followed by its overlay
    /// ([`files`]).
    pub fn load() -> Result<Config, String> {
        Config::load_files(&files())
    }

    /// Read `files` in order; later ones override earlier ones.
    pub fn load_files(files: &[PathBuf]) -> Result<Config, String> {
        let docs: Vec<_> = files.iter().map(|f| read_doc(f)).collect();
        Config::merge(files, &docs)
    }

    /// [`Config::load_files`] over files already read with [`read_doc`],
    /// so an edit that needs the merge parses neither again (acs-siqo).
    /// The first error in file order wins.
    pub fn merge(
        files: &[PathBuf],
        docs: &[Result<Option<yaml::Document>, String>],
    ) -> Result<Config, String> {
        let mut c = Config::default();
        for (f, d) in files.iter().zip(docs) {
            if let Some(doc) = d.as_ref().map_err(Clone::clone)? {
                c.apply(f, &doc.root)?;
                c.files.push(f.clone());
            }
        }
        c.check()?;
        Ok(c)
    }

    /// What only the merged files can get wrong: one file may set an
    /// alias's identity_file over another's hosts, but together they must
    /// name a host.
    pub fn check(&self) -> Result<(), String> {
        if let Some(a) = self.hosts.iter().find(|a| a.entries.is_empty()) {
            return Err(format!("{}: aliases.{}: no hosts listed", a.origin, a.name));
        }
        for a in &self.hosts {
            self.tunnel_chain(&a.name)?;
        }
        Ok(())
    }

    /// The aliases `name`'s hosts are tunnelled through, nearest first
    /// (acs-s9hl): `tunnel_via`, then that alias's own, and so on. An
    /// error, naming the setting's line, for a `tunnel_via` that names no
    /// alias or leads back round to one already in the chain.
    pub fn tunnel_chain<'a>(&'a self, name: &'a str) -> Result<Vec<&'a str>, String> {
        let mut chain = vec![name];
        let mut at = self.alias(name);
        while let Some(a) = at {
            let Some(via) = &a.tunnel_via else { break };
            let seen = chain.contains(&via.value.as_str());
            chain.push(&via.value);
            at = self.alias(&via.value);
            let why = match (seen, at) {
                (true, _) => format!(
                    "the aliases tunnel through each other ({})",
                    chain.join(" -> ")
                ),
                (false, None) => format!("no alias '{}' to tunnel through", via.value),
                (false, Some(_)) => continue,
            };
            let origin = via.origin.clone().unwrap_or_default();
            return Err(format!("{origin}: aliases.{}: tunnel_via: {why}", a.name));
        }
        chain.remove(0);
        Ok(chain)
    }

    /// Merge one file's settings over what is there.
    pub fn apply(&mut self, file: &Path, root: &Node) -> Result<(), String> {
        let at = |n: &Node| Origin {
            file: file.to_path_buf(),
            line: n.line,
        };
        let fail = |n: &Node, msg: String| format!("{}: {msg}", at(n));
        let entries = match &root.value {
            Value::Null => return Ok(()),
            Value::Map(m) => m,
            other => {
                return Err(fail(
                    root,
                    format!(
                        "expected settings as 'key: value' lines, found {}",
                        other.kind()
                    ),
                ))
            }
        };
        for (key, node) in entries {
            if node.value == Value::Null {
                continue;
            }
            if let Some((d, f)) = setting(key).and_then(|d| Some((d, d.global.as_ref()?))) {
                let value = d
                    .read(node)
                    .map_err(|e| fail(node, format!("{key}: {e}")))?;
                (f.get_mut)(self).set(value, Some(at(node)));
                continue;
            }
            match key.as_str() {
                "aliases" => {
                    let aliases = node.value.map().ok_or_else(|| {
                        fail(
                            node,
                            format!(
                                "aliases: expected a mapping of alias names, found {}",
                                node.value.kind()
                            ),
                        )
                    })?;
                    for (name, n) in aliases {
                        validate_alias(name).map_err(|e| fail(n, e))?;
                        let new = alias_parts(name, n, &at)?;
                        match self.hosts.iter_mut().find(|a| a.name == *name) {
                            Some(alias) => alias.merge(new),
                            None => self.hosts.push(new),
                        }
                    }
                }
                // Renamed (acs-msy): say so rather than call it unknown.
                "hosts" => {
                    return Err(fail(
                        node,
                        "'hosts' is now 'aliases': rename the key".into(),
                    ))
                }
                other => {
                    return Err(fail(
                        node,
                        format!(
                            "unknown setting '{other}' (known: {})",
                            key_list(globals(), "aliases")
                        ),
                    ))
                }
            }
        }
        Ok(())
    }

    /// The alias called `name`, if there is one.
    pub fn alias(&self, name: &str) -> Option<&Alias> {
        self.hosts.iter().find(|a| a.name == name)
    }

    /// `redraw_on_reconnect` for a session reached as `name` (`[user@]<alias>`,
    /// or `None` for a plain host): the alias's own setting, else the global
    /// one.
    pub fn redraw_on_reconnect_for(&self, name: Option<&str>) -> &Setting<bool> {
        name.and_then(|n| self.alias(crate::alias::split_user(n).1))
            .and_then(|a| a.redraw_on_reconnect.as_ref())
            .unwrap_or(&self.redraw_on_reconnect)
    }

    /// `reachability_timeout` for `alias`: its own setting, else the global
    /// one.
    pub fn reachability_timeout_for<'a>(&'a self, alias: &'a Alias) -> &'a Setting<Duration> {
        alias
            .reachability_timeout
            .as_ref()
            .unwrap_or(&self.reachability_timeout)
    }

    /// `reachability_interval` for a host reached through `alias` (or
    /// none): the alias's own setting, else the global one.
    pub fn reachability_interval_for<'a>(
        &'a self,
        alias: Option<&'a Alias>,
    ) -> &'a Setting<Duration> {
        alias
            .and_then(|a| a.reachability_interval.as_ref())
            .unwrap_or(&self.reachability_interval)
    }

    /// `persist` for a host reached through `alias` as its `entry`: the
    /// entry's own setting, else the alias's, else the global one (DESIGN
    /// §5.3). Without an entry in use (none of the alias's hosts answered)
    /// the alias decides.
    pub fn persist_for<'a>(
        &'a self,
        alias: Option<&'a Alias>,
        entry: Option<&'a HostEntry>,
    ) -> &'a Setting<bool> {
        entry
            .and_then(|e| e.persist.as_ref())
            .or_else(|| alias.and_then(|a| a.persist.as_ref()))
            .unwrap_or(&self.persist)
    }

    /// `title_prefix` for a host reached through `alias` as its `entry`:
    /// the entry's own setting, else the alias's, else the global one
    /// (acs-1ncw), as `persist` goes.
    pub fn title_prefix_for<'a>(
        &'a self,
        alias: Option<&'a Alias>,
        entry: Option<&'a HostEntry>,
    ) -> &'a Setting<String> {
        entry
            .and_then(|e| e.title_prefix.as_ref())
            .or_else(|| alias.and_then(|a| a.title_prefix.as_ref()))
            .unwrap_or(&self.title_prefix)
    }

    /// `reachability_tcp` for `alias`: its own setting, else the global
    /// one.
    pub fn reachability_tcp_for<'a>(&'a self, alias: &'a Alias) -> &'a Setting<bool> {
        alias
            .reachability_tcp
            .as_ref()
            .unwrap_or(&self.reachability_tcp)
    }

    /// `prefer_local_network` for `alias`: its own setting, else the global
    /// one.
    pub fn prefer_local_network_for<'a>(&'a self, alias: &'a Alias) -> &'a Setting<bool> {
        alias
            .prefer_local_network
            .as_ref()
            .unwrap_or(&self.prefer_local_network)
    }

    /// `local_forwards` for a session reached as `name` (`[user@]<alias>`,
    /// or `None` for a plain host): the alias's own setting, else the
    /// global one (acs-odd). An alias that sets `none` — an empty list —
    /// forwards nothing whatever the global setting says.
    pub fn local_forwards_for(&self, name: Option<&str>) -> &Setting<Vec<String>> {
        name.and_then(|n| self.alias(crate::alias::split_user(n).1))
            .and_then(|a| a.local_forwards.as_ref())
            .unwrap_or(&self.local_forwards)
    }
}

/// Whether `name` can go where ssh takes a host or a login name: not
/// empty, and no `@`, space or control character. The one rule for an
/// alias, a host and a user (a host and an alias may not start with `-`
/// either).
fn plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('@')
        && !name.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// An alias is used where a host name goes: no `@`, spaces or leading `-`.
pub fn validate_alias(alias: &str) -> Result<(), String> {
    if !plain_name(alias) || alias.starts_with('-') {
        return Err(format!(
            "bad alias name '{alias}' (no '@', spaces or leading '-')"
        ));
    }
    Ok(())
}

/// `true` or `false`, in any case (YAML 1.2), as a file and `acs config
/// set` both take it.
pub fn parse_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// A true-or-false node: see [`parse_bool`].
pub fn bool_value(n: &Node) -> Result<bool, String> {
    match &n.value {
        Value::Scalar(s) if s.style == yaml::Style::Plain => {
            parse_bool(&s.text).ok_or_else(|| format!("expected true or false, found '{}'", s.text))
        }
        Value::Scalar(s) => Err(format!(
            "expected true or false, found the string \"{}\"",
            s.text
        )),
        other => Err(format!("expected true or false, found {}", other.kind())),
    }
}

/// A duration setting's node: see [`parse_duration`].
fn duration_value(n: &Node, min: Duration, max: Duration) -> Result<Duration, String> {
    match &n.value {
        Value::Scalar(s) => parse_duration(&s.text, min, max),
        other => Err(format!(
            "expected a duration such as 500ms or 2s, found {}",
            other.kind()
        )),
    }
}

/// A `reachability_timeout`: see [`parse_duration`].
pub fn parse_timeout(text: &str) -> Result<Duration, String> {
    parse_duration(text, MIN_REACHABILITY_TIMEOUT, MAX_REACHABILITY_TIMEOUT)
}

/// A duration as `500ms`, `0.5s`, `2s`, or a bare number of seconds
/// (`0.5`); to the millisecond, within the setting's bounds from
/// [`SETTINGS`] (`reachability_timeout`: 1 ms to a minute;
/// `reachability_interval`: 100 ms to an hour).
pub fn parse_duration(text: &str, min: Duration, max: Duration) -> Result<Duration, String> {
    let bad = || format!("expected a duration such as 500ms or 2s, found '{text}'");
    let t = text.trim();
    let (number, scale) = match t.strip_suffix("ms") {
        Some(n) => (n, 1.0),
        None => (t.strip_suffix('s').unwrap_or(t), 1000.0),
    };
    let number = number.trim_end();
    // Decimal figures and at most one point: no sign, exponent, inf or nan.
    if number.is_empty()
        || number == "."
        || !number.chars().all(|c| c.is_ascii_digit() || c == '.')
        || number.matches('.').count() > 1
    {
        return Err(bad());
    }
    let ms = (number.parse::<f64>().map_err(|_| bad())? * scale).round();
    let d = Duration::from_millis(ms.clamp(0.0, u64::MAX as f64) as u64);
    if d < min {
        return Err(format!(
            "'{text}' is too short: at least {}",
            format_timeout(min)
        ));
    }
    if d > max {
        return Err(format!(
            "'{text}' is too long: at most {}",
            format_timeout(max)
        ));
    }
    Ok(d)
}

/// A duration as [`parse_timeout`] reads it: `2s` if whole seconds, else
/// `500ms`.
pub fn format_timeout(d: Duration) -> String {
    let ms = d.as_millis();
    if ms % 1000 == 0 {
        format!("{}s", ms / 1000)
    } else {
        format!("{ms}ms")
    }
}

/// A host entry's `local_networks` (acs-9yv): a list of CIDR networks, or
/// one value holding them separated by commas (as `acs config host add
/// --local-networks` takes them).
fn networks_value(n: &Node) -> Result<Vec<LocalNet>, String> {
    match &n.value {
        Value::Seq(items) => items
            .iter()
            .map(|i| match &i.value {
                Value::Scalar(s) => LocalNet::parse(&s.text),
                other => Err(format!(
                    "expected a network such as 172.16.0.0/16, found {}",
                    other.kind()
                )),
            })
            .collect(),
        Value::Scalar(s) => parse_networks(&s.text),
        other => Err(format!(
            "expected a list of networks such as [172.16.0.0/16, fd00::/48], found {}",
            other.kind()
        )),
    }
}

/// Networks separated by commas, as `acs config host add --local-networks`
/// takes them; no network at all is an empty list.
pub fn parse_networks(text: &str) -> Result<Vec<LocalNet>, String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(LocalNet::parse)
        .collect()
}

/// A `local_forwards` (acs-odd): a list of `-L` specs, or one value holding
/// them separated by commas (as `acs config set` takes them). Each is
/// checked with [`crate::ssh::check_local_forward`], the very checker the
/// command line's `-L` uses, so a spec is refused when the file is read
/// rather than by ssh on every dial.
fn forwards_value(n: &Node) -> Result<Vec<String>, String> {
    match &n.value {
        Value::Seq(items) => items
            .iter()
            .map(|i| match &i.value {
                Value::Scalar(s) => crate::ssh::check_local_forward(&s.text)
                    .map(|()| s.text.clone())
                    .map_err(|e| format!("{e}{}", on_line(i.line))),
                other => Err(format!(
                    "expected a forward such as 8080:localhost:80, found {}{}",
                    other.kind(),
                    on_line(i.line)
                )),
            })
            .collect(),
        Value::Scalar(s) => parse_forwards(&s.text),
        other => Err(format!(
            "expected a list of forwards such as [8080:localhost:80], found {}",
            other.kind()
        )),
    }
}

/// `-L` specs separated by commas, as `acs config set local_forwards` takes
/// them; [`NO_FORWARDS`] (any case) is no forward at all, which is how an
/// alias suppresses the global list.
pub fn parse_forwards(text: &str) -> Result<Vec<String>, String> {
    if text.trim().eq_ignore_ascii_case(NO_FORWARDS) {
        return Ok(Vec::new());
    }
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| crate::ssh::check_local_forward(s).map(|()| s.to_string()))
        .collect()
}

/// A login name: see [`plain_name`].
pub fn login_name(u: &str) -> Result<String, String> {
    match plain_name(u) {
        true => Ok(u.to_string()),
        false => Err(format!("bad login name '{u}'")),
    }
}

fn name_value(n: &Node) -> Result<String, String> {
    string_value(n).and_then(|u| login_name(&u))
}

fn string_value(n: &Node) -> Result<String, String> {
    match &n.value {
        Value::Scalar(s) if !s.text.is_empty() => Ok(s.text.clone()),
        Value::Scalar(_) => Err("expected a name, found an empty string".into()),
        other => Err(format!("expected a name, found {}", other.kind())),
    }
}

/// `~` or `~/…` with `$HOME`, as the shell expands a `-i` typed on the
/// command line; anything else (`~user/…` too) as is, for ssh to expand.
pub fn expand_home(path: &str) -> String {
    let home = crate::sys::env_nonempty("HOME").and_then(|h| h.into_string().ok());
    match (home, path.strip_prefix('~')) {
        (Some(h), Some(rest)) if rest.is_empty() || rest.starts_with('/') => format!("{h}{rest}"),
        _ => path.to_string(),
    }
}

/// A path, kept as written (`~` is expanded where it is used).
fn path_value(n: &Node) -> Result<String, String> {
    match &n.value {
        Value::Scalar(s) if !s.text.is_empty() && !s.text.chars().any(char::is_control) => {
            Ok(s.text.clone())
        }
        Value::Scalar(_) => Err("expected a file path, found an empty string".into()),
        other => Err(format!("expected a file path, found {}", other.kind())),
    }
}

/// A host entry's `identity_file`: see [`path_value`]; `None` for an empty
/// value.
fn identity_file(
    n: &Node,
    at: &dyn Fn(&Node) -> Origin,
) -> Result<Option<Setting<String>>, String> {
    if n.value == Value::Null {
        return Ok(None);
    }
    path_value(n).map(|value| {
        Some(Setting {
            value,
            origin: Some(at(n)),
        })
    })
}

impl Alias {
    /// Merge another file's part of this alias over it: its hosts after
    /// these, and the settings it sets over these (DESIGN §7.2).
    fn merge(&mut self, mut from: Alias) {
        self.entries.append(&mut from.entries);
        // Replaced whole, never merged key by key (KNOCK_DESIGN §6.1).
        if from.knock.is_some() {
            self.knock = from.knock.take();
        }
        for f in alias_settings().filter_map(|d| d.alias.as_ref()) {
            if let Some((value, origin)) = (f.get)(&from).get() {
                (f.get_mut)(self).set(value, origin);
            }
        }
    }
}

/// One file's part of `aliases.<name>`: a list of entries, one entry
/// without the list, or a mapping of the alias's settings and its `hosts`
/// (which another file may supply instead).
fn alias_parts(name: &str, node: &Node, at: &dyn Fn(&Node) -> Origin) -> Result<Alias, String> {
    let fail = |n: &Node, msg: String| format!("{}: aliases.{name}: {msg}", at(n));
    let mut alias = Alias {
        name: name.to_string(),
        origin: at(node),
        ..Alias::default()
    };
    let list = match &node.value {
        Value::Map(m) if !m.iter().any(|(k, _)| k == "host") => {
            let mut list = None;
            for (k, v) in m {
                if k == "hosts" {
                    list = Some(v).filter(|v| v.value != Value::Null);
                    continue;
                }
                if k == KNOCK {
                    alias.knock = knock_setting(v, at).map_err(|(line, e)| {
                        format!("{}: aliases.{name}: {KNOCK}: {e}", Origin { line, ..at(v) })
                    })?;
                    continue;
                }
                match setting(k).and_then(|d| Some((d, d.alias.as_ref()?))) {
                    Some(_) if v.value == Value::Null => {}
                    Some((d, f)) => {
                        let value = d.read(v).map_err(|e| fail(v, format!("{k}: {e}")))?;
                        (f.get_mut)(&mut alias).set(value, Some(at(v)));
                    }
                    None => {
                        return Err(fail(
                            v,
                            format!(
                                "unknown key '{k}' (an alias takes {}; a single host entry needs 'host: <name>')",
                                key_list(alias_settings(), "knock, hosts")
                            ),
                        ))
                    }
                }
            }
            match list {
                Some(l) => l,
                None => return Ok(alias),
            }
        }
        _ => node,
    };
    let items: Vec<&Node> = match &list.value {
        Value::Seq(v) => v.iter().collect(),
        Value::Map(_) => vec![list],
        _ => {
            return Err(fail(
                list,
                format!(
                    "expected a list of hosts ('- host: name'), found {}",
                    list.value.kind()
                ),
            ))
        }
    };
    for item in items {
        alias
            .entries
            .push(host_entry(item, at).map_err(|e| fail(item, e))?);
    }
    if alias.entries.is_empty() {
        return Err(fail(list, "no hosts listed".into()));
    }
    Ok(alias)
}

/// Name the field (and its line) in an error about its value.
fn field<T>(key: &str, n: &Node, r: Result<T, String>) -> Result<T, String> {
    r.map_err(|e| format!("{key}: {e}{}", on_line(n.line)))
}

fn host_entry(item: &Node, at: &dyn Fn(&Node) -> Origin) -> Result<HostEntry, String> {
    let fields = item.value.map().ok_or_else(|| {
        format!(
            "expected a host entry ('host: name', optional 'user', 'reachability_check' and 'identity_file'), found {}",
            item.value.kind()
        )
    })?;
    let mut host = None;
    let mut user = None;
    let mut check = true;
    let mut prefer = false;
    let mut identity = None;
    let mut persist = None;
    let mut networks = Vec::new();
    let mut knock = None;
    let mut title_prefix = None;
    for (k, v) in fields {
        match k.as_str() {
            "host" => {
                let h = field(k, v, string_value(v))?;
                if h.starts_with('-') || !plain_name(&h) {
                    return Err(format!(
                        "host: bad host name '{h}' (put a login name in 'user')"
                    ));
                }
                host = Some(h);
            }
            "user" => {
                if v.value != Value::Null {
                    user = Some(field(k, v, name_value(v))?);
                }
            }
            "reachability_check" => {
                if v.value != Value::Null {
                    check = field(k, v, bool_value(v))?;
                }
            }
            "prefer" => {
                if v.value != Value::Null {
                    prefer = field(k, v, bool_value(v))?;
                }
            }
            "identity_file" => identity = field(k, v, identity_file(v, at))?,
            KNOCK => {
                knock = knock_setting(v, at)
                    .map_err(|(line, e)| format!("{k}: {e}{}", on_line(line)))?
            }
            "local_networks" => {
                if v.value != Value::Null {
                    networks = field(k, v, networks_value(v))?;
                }
            }
            "persist" => {
                if v.value != Value::Null {
                    persist = Some(Setting {
                        value: field(k, v, bool_value(v))?,
                        origin: Some(at(v)),
                    });
                }
            }
            "title_prefix" => {
                if v.value != Value::Null {
                    let t = string_value(v).and_then(|t| parse_title_prefix(&t));
                    title_prefix = Some(Setting {
                        value: field(k, v, t)?,
                        origin: Some(at(v)),
                    });
                }
            }
            other => {
                return Err(format!(
                    "unknown key '{other}' in a host entry (known: {})",
                    HOST_KEYS.join(", ")
                ))
            }
        }
    }
    let host = host.ok_or("a host entry needs 'host: <name>'")?;
    Ok(HostEntry {
        host,
        user,
        reachability_check: check,
        prefer,
        identity_file: identity,
        persist,
        local_networks: networks,
        knock,
        title_prefix,
        origin: at(item),
        jump: None,
    })
}

/// A `knock` on an entry or an alias (KNOCK_DESIGN §6.1): `None` for an
/// empty value, which sets nothing; a value of `None` for `none`. An error
/// comes with the line it is about, an inner key's own in a mapping.
fn knock_setting(
    n: &Node,
    at: &dyn Fn(&Node) -> Origin,
) -> Result<Option<Setting<Option<Knock>>>, (usize, String)> {
    if n.value == Value::Null {
        return Ok(None);
    }
    knock_value(n).map(|value| {
        Some(Setting {
            value,
            origin: Some(at(n)),
        })
    })
}

/// A knock's node: `none`, a sequence (the short form, with the default
/// timing), or a mapping of [`crate::knock::KNOCK_KEYS`] with a `sequence`.
/// The mapping is the whole knock: what it leaves out is the default, not
/// another level's (§6.1).
fn knock_value(n: &Node) -> Result<Option<Knock>, (usize, String)> {
    use crate::knock::{self, KNOCK_KEYS};
    let at = |m: &Node| {
        let line = m.line;
        move |e: String| (line, e)
    };
    let fields = match &n.value {
        Value::Scalar(s) if s.text.trim().eq_ignore_ascii_case(knock::NO_KNOCK) => return Ok(None),
        Value::Scalar(s) => return Knock::parse(&s.text).map(Some).map_err(at(n)),
        Value::Map(m) => m,
        other => {
            return Err((
                n.line,
                format!(
                    "expected a sequence such as 7000,8000:udp,9000, or a mapping of {KNOCK_KEYS}, found {}",
                    other.kind()
                ),
            ))
        }
    };
    // The default timing, each key in turn set over it; no sequence until
    // its key gives one.
    let mut knock = Knock {
        sequence: Vec::new(),
        delay: knock::DEFAULT_DELAY,
        wait: knock::DEFAULT_WAIT,
        host: None,
    };
    let mut sequenced = false;
    for (k, v) in fields {
        let known = k == "sequence" || matches!(k.as_str(), "delay" | "wait" | "host");
        if !known {
            return Err((
                v.line,
                format!("unknown key '{k}' (a knock takes {KNOCK_KEYS})"),
            ));
        }
        let text = match &v.value {
            Value::Null => continue,
            Value::Scalar(s) => s.text.as_str(),
            other => {
                return Err((
                    v.line,
                    format!("{k}: expected a value, found {}", other.kind()),
                ))
            }
        };
        let set = match k.as_str() {
            "sequence" => Knock::parse(text)
                .map(|s| knock.sequence = s.sequence)
                .map_err(|e| format!("{k}: {e}")),
            _ => knock.set(k, text).map(drop),
        };
        set.map_err(|e| (v.line, e))?;
        sequenced |= k == "sequence";
    }
    if !sequenced {
        return Err((
            n.line,
            "a knock mapping needs 'sequence: <ports>', such as 7000,8000:udp,9000".to_string(),
        ));
    }
    Knock::new(knock.sequence, knock.delay, knock.wait, knock.host)
        .map(Some)
        .map_err(at(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    fn files(dir: &TempDir, global: &str, local: &str) -> Vec<PathBuf> {
        let g = dir.path().join("global.yaml");
        let l = dir.path().join("local.yaml");
        std::fs::write(&g, global).unwrap();
        std::fs::write(&l, local).unwrap();
        vec![g, l]
    }

    fn load(global: &str, local: &str) -> Result<Config, String> {
        let dir = TempDir::new();
        Config::load_files(&files(&dir, global, local))
    }

    /// acs-s9hl: `tunnel_via` names an alias, possibly one in another
    /// file, and the chain it starts never comes back round.
    #[test]
    fn tunnel_via_names_an_alias_and_never_a_cycle() {
        let c = load(
            "aliases:\n  f:\n    tunnel_via: g\n    hosts:\n      - host: f.local\n",
            "aliases:\n  g:\n    - host: g.lan\n",
        )
        .unwrap();
        let via = c.alias("f").unwrap().tunnel_via.as_ref().unwrap();
        assert_eq!(via.value, "g");
        assert_eq!(via.origin.as_ref().unwrap().line, 3);
        assert_eq!(c.tunnel_chain("f").unwrap(), ["g"]);
        assert!(c.tunnel_chain("g").unwrap().is_empty());
        let cases: &[(&str, &str)] = &[
            (
                "aliases:\n  f:\n    tunnel_via: nowhere\n    hosts:\n      - host: a\n",
                ":3: aliases.f: tunnel_via: no alias 'nowhere' to tunnel through",
            ),
            (
                "aliases:\n  f:\n    tunnel_via: f\n    hosts:\n      - host: a\n",
                ":3: aliases.f: tunnel_via: the aliases tunnel through each other (f -> f)",
            ),
            (
                "aliases:\n  f:\n    tunnel_via: g\n    hosts:\n      - host: a\n  g:\n    tunnel_via: h\n    hosts:\n      - host: b\n  h:\n    tunnel_via: g\n    hosts:\n      - host: c\n",
                ":11: aliases.h: tunnel_via: the aliases tunnel through each other (f -> g -> h -> g)",
            ),
            (
                "aliases:\n  f:\n    tunnel_via: me@g\n    hosts:\n      - host: a\n",
                ":3: aliases.f: tunnel_via: bad alias name 'me@g'",
            ),
        ];
        for (yaml, want) in cases {
            let e = load(yaml, "").unwrap_err();
            assert!(e.contains(want), "{e}\nwanted {want}");
        }
    }

    fn hosts(c: &Config, alias: &str) -> Vec<String> {
        c.alias(alias)
            .unwrap()
            .entries
            .iter()
            .map(|e| format!("{}/{}", e.destination(), e.reachability_check))
            .collect()
    }

    #[test]
    fn defaults_without_files() {
        let dir = TempDir::new();
        let c = Config::load_files(&[dir.path().join("none.yaml")]).unwrap();
        assert!(c.install_on_remote.value);
        assert_eq!(c.install_on_remote.origin, None);
        assert!(c.command_bell.value);
        assert!(c.hosts.is_empty());
        assert!(c.files.is_empty());
        assert_eq!(c, Config::default());
    }

    #[test]
    fn local_scalars_override_global_ones() {
        let c = load("install_on_remote: false\n", "install_on_remote: true\n").unwrap();
        assert!(c.install_on_remote.value);
        let o = c.install_on_remote.origin.unwrap();
        assert!(o.file.ends_with("local.yaml") && o.line == 1, "{o}");

        let c = load("install_on_remote: false\n", "# nothing here\n").unwrap();
        assert!(!c.install_on_remote.value);
        assert!(c
            .install_on_remote
            .origin
            .unwrap()
            .file
            .ends_with("global.yaml"));

        // An empty value sets nothing.
        let c = load("install_on_remote: false\n", "install_on_remote:\n").unwrap();
        assert!(!c.install_on_remote.value);
    }

    #[test]
    fn host_maps_merge_and_lists_concatenate() {
        let g = "aliases:\n  devbox:\n    - host: devbox.lan\n  nas:\n    - host: nas.lan\n      reachability_check: false\n";
        let l = "aliases:\n  devbox:\n    - host: devbox.example.com\n      user: me\n  pi:\n    host: pi.lan\n";
        let c = load(g, l).unwrap();
        assert_eq!(
            hosts(&c, "devbox"),
            ["devbox.lan/true", "me@devbox.example.com/true"]
        );
        assert_eq!(hosts(&c, "nas"), ["nas.lan/false"]);
        // A single entry needs no list.
        assert_eq!(hosts(&c, "pi"), ["pi.lan/true"]);
        let order: Vec<&str> = c.hosts.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(order, ["devbox", "nas", "pi"]);
        let second = &c.alias("devbox").unwrap().entries[1];
        assert!(second.origin.file.ends_with("local.yaml"));
        assert_eq!(second.origin.line, 3);
    }

    #[test]
    fn errors_name_the_file_and_line() {
        let cases: &[(&str, &str)] = &[
            (
                "install_on_remote: maybe\n",
                ":1: install_on_remote: expected true or false",
            ),
            (
                "install_on_remote: \"true\"\n",
                ":1: install_on_remote: expected true or false, found the string",
            ),
            (
                "x: 1\n",
                ":1: unknown setting 'x' (known: install_on_remote, update_check, command_bell, redraw_on_reconnect, reachability_timeout, reachability_tcp, persist, reachability_interval, prefer_local_network, local_forwards, title_prefix, aliases)",
            ),
            ("aliases: [a]\n", ":1: aliases: expected a mapping"),
            // acs-9yv: a bad network on a host entry, and the setting's
            // old homes -- global and per alias -- which it no longer has.
            (
                "aliases:\n  d:\n    - host: a\n      local_networks: [172.16.0.0]\n",
                ":3: aliases.d: local_networks: expected a network such as 172.16.0.0/16 or fd00::/48, found '172.16.0.0' (line 4)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      local_networks: [0.0.0.0/0]\n",
                ":3: aliases.d: local_networks: '0.0.0.0/0': a /0 network is every address (line 4)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      local_networks: [172.16.0.0/16, fd00::/200]\n",
                ":3: aliases.d: local_networks: 'fd00::/200': /200 is too long for an IPv6 network (at most /128) (line 4)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      local_networks: {a: b}\n",
                ":3: aliases.d: local_networks: expected a list of networks such as [172.16.0.0/16, fd00::/48], found a mapping (line 4)",
            ),
            (
                "local_networks: [172.16.0.0/16]\n",
                ":1: unknown setting 'local_networks'",
            ),
            (
                "aliases:\n  d:\n    local_networks: [172.16.0.0/16]\n    hosts: [a]\n",
                ":3: aliases.d: unknown key 'local_networks'",
            ),
            // acs-msy: the old name of the key says what it is now.
            (
                "command_bell: false\nhosts:\n  d:\n    - host: a\n",
                ":2: 'hosts' is now 'aliases': rename the key",
            ),
            (
                "aliases:\n  d: foo\n",
                ":2: aliases.d: expected a list of hosts",
            ),
            (
                "aliases:\n  d:\n    - user: me\n",
                ":3: aliases.d: a host entry needs 'host: <name>'",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      port: 22\n",
                ":3: aliases.d: unknown key 'port'",
            ),
            (
                "aliases:\n  d:\n    - host: me@a\n",
                ":3: aliases.d: host: bad host name",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      reachability_check: 1\n",
                "reachability_check: expected true or false, found '1' (line 4)",
            ),
            ("aliases:\n  d: []\n", ":2: aliases.d: no hosts listed"),
            (
                "aliases:\n  a@b:\n    - host: x\n",
                ":2: bad alias name 'a@b'",
            ),
            ("- 1\n", ":1: expected settings as 'key: value' lines"),
            ("a: 1\n  b: 2\n", ":2: unexpected indentation"),
        ];
        for (src, want) in cases {
            let e = load("", src).unwrap_err();
            assert!(e.contains("local.yaml") && e.contains(want), "{src:?}: {e}");
        }
    }

    /// acs-gydj: an alias, a host and a login name share one rule; a host
    /// or a user with a control character in it was let through to ssh,
    /// where an alias with one was refused.
    #[test]
    fn alias_host_and_user_names_share_one_rule() {
        for (src, want) in [
            (
                "aliases:\n  d:\n    - host: \"a\\u0001b\"\n",
                "host: bad host name",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      user: \"m\\u0001e\"\n",
                "user: bad login name",
            ),
            (
                "aliases:\n  \"d\\u0001\":\n    - host: a\n",
                "bad alias name",
            ),
            ("aliases:\n  d:\n    - host: -a\n", "host: bad host name"),
            ("aliases:\n  -d:\n    - host: a\n", "bad alias name"),
        ] {
            let e = load("", src).unwrap_err();
            assert!(e.contains(want), "{src:?}: {e}");
        }
        // A login name may start with '-', as it always could.
        let c = load("", "aliases:\n  d:\n    - host: a\n      user: -me\n").unwrap();
        assert_eq!(c.alias("d").unwrap().entries[0].destination(), "-me@a");
    }

    fn identity(s: &Option<Setting<String>>) -> Option<String> {
        s.as_ref().map(|s| {
            let o = s.origin.as_ref().unwrap();
            let f = o.file.file_name().unwrap().to_string_lossy();
            format!("{}@{f}:{}", s.value, o.line)
        })
    }

    /// acs-whco: an unquoted `~` or `null` is unset, never the text "~"
    /// (which became `-i $HOME` and `-l '~'`); a quoted one stays a string.
    #[test]
    fn an_unquoted_tilde_or_null_is_unset_not_text() {
        let src = "aliases:\n  devbox:\n    identity_file: ~\n    user: null\n    hosts:\n      - host: devbox.lan\n        user: ~\n        identity_file: Null\n";
        let c = load("", src).unwrap();
        let d = c.alias("devbox").unwrap();
        assert!(d.identity_file.is_none());
        assert!(d.user.is_none());
        assert!(d.entries[0].identity_file.is_none());
        assert!(d.entries[0].user.is_none());

        let src = "aliases:\n  devbox:\n    user: '~'\n    hosts:\n      - host: devbox.lan\n";
        let c = load("", src).unwrap();
        assert_eq!(c.alias("devbox").unwrap().user.as_ref().unwrap().value, "~");
    }

    #[test]
    fn identity_files_at_the_alias_and_the_entry() {
        let l = "\
aliases:
  devbox:
    identity_file: ~/.ssh/id_devbox
    hosts:
      - host: devbox.lan
        identity_file: ~/.ssh/id_lan
      - host: devbox.example.com
  nas: {identity_file: /keys/nas, hosts: [{host: nas.lan}]}
  pi:
    host: pi.lan
    identity_file: ~/.ssh/id_pi
";
        let c = load("", l).unwrap();
        let d = c.alias("devbox").unwrap();
        assert_eq!(
            identity(&d.identity_file).as_deref(),
            Some("~/.ssh/id_devbox@local.yaml:3")
        );
        assert_eq!(
            identity(&d.entries[0].identity_file).as_deref(),
            Some("~/.ssh/id_lan@local.yaml:6")
        );
        assert_eq!(d.entries[1].identity_file, None);
        assert_eq!(hosts(&c, "devbox").len(), 2);
        let nas = c.alias("nas").unwrap();
        assert_eq!(nas.identity_file.as_ref().unwrap().value, "/keys/nas");
        assert_eq!(hosts(&c, "nas"), ["nas.lan/true"]);
        // One entry without a list keeps its own key: it is not the alias's.
        let pi = c.alias("pi").unwrap();
        assert_eq!(pi.identity_file, None);
        assert_eq!(
            pi.entries[0].identity_file.as_ref().unwrap().value,
            "~/.ssh/id_pi"
        );
    }

    /// acs-h4p4: an alias's `user`, parsed like an entry's, replaced by the
    /// local file's, and refused when it is no login name.
    #[test]
    fn an_alias_user_is_read_and_the_local_one_replaces_the_global() {
        let g = "aliases:\n  d:\n    user: svc\n    hosts:\n      - host: a\n";
        let c = load(g, "aliases:\n  d:\n    user: me\n").unwrap();
        let d = c.alias("d").unwrap();
        assert_eq!(identity(&d.user).as_deref(), Some("me@local.yaml:3"));
        // The entry itself keeps no user: the alias's is applied on resolve.
        assert_eq!(d.entries[0].user, None);
        assert_eq!(
            identity(&load(g, "").unwrap().alias("d").unwrap().user).as_deref(),
            Some("svc@global.yaml:3")
        );
        for src in [
            "aliases:\n  d:\n    user: \"m\\u0001e\"\n    hosts: [{host: a}]\n",
            "aliases:\n  d:\n    user: \"m e\"\n    hosts: [{host: a}]\n",
            "aliases:\n  d:\n    user: [me]\n    hosts: [{host: a}]\n",
        ] {
            let e = load("", src).unwrap_err();
            assert!(e.contains("user: "), "{src:?}: {e}");
        }
    }

    #[test]
    fn the_local_alias_identity_replaces_the_global_one() {
        let g = "aliases:\n  devbox:\n    identity_file: /etc/key\n    hosts:\n      - host: devbox.lan\n";
        // A file may set only the alias's key, over another file's hosts.
        let l = "aliases:\n  devbox:\n    identity_file: ~/.ssh/mine\n";
        let c = load(g, l).unwrap();
        let d = c.alias("devbox").unwrap();
        assert_eq!(
            identity(&d.identity_file).as_deref(),
            Some("~/.ssh/mine@local.yaml:3")
        );
        assert_eq!(hosts(&c, "devbox"), ["devbox.lan/true"]);
        assert!(d.origin.file.ends_with("global.yaml"));

        // An empty value sets nothing; a list adds hosts and keeps the key.
        let c = load(g, "aliases:\n  devbox:\n    identity_file:\n").unwrap();
        assert_eq!(
            identity(&c.alias("devbox").unwrap().identity_file).as_deref(),
            Some("/etc/key@global.yaml:3")
        );
        let c = load(g, "aliases:\n  devbox:\n    - host: devbox.example.com\n").unwrap();
        assert_eq!(
            c.alias("devbox")
                .unwrap()
                .identity_file
                .as_ref()
                .unwrap()
                .value,
            "/etc/key"
        );
        assert_eq!(hosts(&c, "devbox").len(), 2);
    }

    #[test]
    fn an_alias_needs_a_host_in_some_file() {
        let e = load("", "aliases:\n  devbox:\n    identity_file: ~/.ssh/k\n").unwrap_err();
        assert!(
            e.contains("local.yaml:2: aliases.devbox: no hosts listed"),
            "{e}"
        );
        let e = load(
            "",
            "aliases:\n  devbox:\n    identity_file: k\n    hosts: []\n",
        )
        .unwrap_err();
        assert!(
            e.contains("local.yaml:4: aliases.devbox: no hosts listed"),
            "{e}"
        );
    }

    #[test]
    fn identity_file_errors_name_the_file_and_line() {
        let cases: &[(&str, &str)] = &[
            (
                "aliases:\n  d:\n    identity_file: [a, b]\n    hosts:\n      - host: a\n",
                ":3: aliases.d: identity_file: expected a file path, found a list",
            ),
            (
                "aliases:\n  d:\n    identity_file: \"\"\n",
                ":3: aliases.d: identity_file: expected a file path, found an empty string",
            ),
            (
                "aliases:\n  d:\n    port: 22\n",
                ":3: aliases.d: unknown key 'port' (an alias takes identity_file, user, redraw_on_reconnect, reachability_timeout, reachability_tcp, persist, reachability_interval, prefer_local_network, local_forwards, tunnel_via, title_prefix, knock, hosts; a single host entry needs 'host: <name>')",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      identity_file: {k: v}\n",
                ":3: aliases.d: identity_file: expected a file path, found a mapping (line 4)",
            ),
            (
                "aliases:\n  d:\n    hosts: x\n",
                ":3: aliases.d: expected a list of hosts",
            ),
        ];
        for (src, want) in cases {
            let e = load("", src).unwrap_err();
            assert!(e.contains("local.yaml") && e.contains(want), "{src:?}: {e}");
        }
    }

    #[test]
    fn redraw_on_reconnect_the_alias_over_the_global_over_the_default() {
        let at = |s: &Setting<bool>| {
            let line = s.origin.as_ref().map_or(0, |o| o.line);
            format!("{}@{line}", s.value)
        };
        // Nothing set: on.
        let c = load("", "aliases:\n  d:\n    - host: a\n").unwrap();
        assert_eq!(at(c.redraw_on_reconnect_for(Some("d"))), "true@0");
        assert_eq!(at(c.redraw_on_reconnect_for(None)), "true@0");

        let g = "redraw_on_reconnect: false\naliases:\n  d:\n    - host: a\n  e:\n    - host: b\n";
        let l = "aliases:\n  d:\n    redraw_on_reconnect: true\n";
        let c = load(g, l).unwrap();
        // The alias's own setting wins, as `user@<alias>` too; an alias
        // without one, a plain host and an unknown name take the global one.
        assert_eq!(at(c.redraw_on_reconnect_for(Some("d"))), "true@3");
        assert_eq!(at(c.redraw_on_reconnect_for(Some("me@d"))), "true@3");
        assert_eq!(at(c.redraw_on_reconnect_for(Some("e"))), "false@1");
        assert_eq!(at(c.redraw_on_reconnect_for(None)), "false@1");
        assert_eq!(at(c.redraw_on_reconnect_for(Some("other"))), "false@1");
        let d = c.alias("d").unwrap();
        assert!(d
            .redraw_on_reconnect
            .as_ref()
            .unwrap()
            .origin
            .as_ref()
            .unwrap()
            .file
            .ends_with("local.yaml"));
        assert_eq!(hosts(&c, "d"), ["a/true"]);

        // The local file's alias setting replaces the global file's; an
        // empty value sets nothing.
        let g = "aliases:\n  d:\n    redraw_on_reconnect: false\n    hosts: [{host: a}]\n";
        let c = load(g, "aliases:\n  d:\n    redraw_on_reconnect: true\n").unwrap();
        assert_eq!(at(c.redraw_on_reconnect_for(Some("d"))), "true@3");
        let c = load(g, "aliases:\n  d:\n    redraw_on_reconnect:\n").unwrap();
        assert_eq!(at(c.redraw_on_reconnect_for(Some("d"))), "false@3");

        let e = load(
            "",
            "aliases:\n  d:\n    redraw_on_reconnect: 0\n    hosts: [{host: a}]\n",
        )
        .unwrap_err();
        assert!(
            e.contains(
                "local.yaml:3: aliases.d: redraw_on_reconnect: expected true or false, found '0'"
            ),
            "{e}"
        );
        let e = load("", "redraw_on_reconnect: yes\n").unwrap_err();
        assert!(
            e.contains(":1: redraw_on_reconnect: expected true or false"),
            "{e}"
        );
    }

    #[test]
    fn home_is_expanded_like_the_shell_would() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_home("~/.ssh/id"), format!("{home}/.ssh/id"));
        assert_eq!(expand_home("~"), home);
        for p in ["~bob/.ssh/id", "/abs/~/x", "rel/key", "~x"] {
            assert_eq!(expand_home(p), p);
        }
    }

    #[test]
    fn title_prefix_at_every_level_none_and_placeholders() {
        // acs-1ncw: off by default.
        let c = load("", "aliases:\n  a: [{host: a1}]\n").unwrap();
        assert_eq!(c.title_prefix.value, NO_TITLE_PREFIX);
        assert_eq!(c.title_prefix_for(c.alias("a"), None).value, "none");
        let c = load(
            "title_prefix: 'g: '\n",
            "aliases:\n  a:\n    title_prefix: \"{alias}: \"\n    hosts:\n      - host: a1\n        title_prefix: none\n      - host: a2\n      - host: a3\n        title_prefix: '[{user}@{host} {session}] '\n  b: [{host: b1}]\n",
        )
        .unwrap();
        let a = c.alias("a").unwrap();
        let b = c.alias("b").unwrap();
        let p = |alias, entry| c.title_prefix_for(alias, entry).value.as_str();
        assert_eq!(p(Some(a), Some(&a.entries[0])), "none");
        assert_eq!(p(Some(a), Some(&a.entries[1])), "{alias}: ");
        assert_eq!(
            p(Some(a), Some(&a.entries[2])),
            "[{user}@{host} {session}] "
        );
        assert_eq!(p(Some(a), None), "{alias}: ");
        assert_eq!(p(Some(b), Some(&b.entries[0])), "g: ");
        assert_eq!(p(None, None), "g: ");
        assert_eq!(
            c.title_prefix_for(Some(a), Some(&a.entries[0]))
                .origin
                .as_ref()
                .unwrap()
                .line,
            6
        );
        // A later file's alias setting replaces an earlier one's.
        let c = load(
            "aliases:\n  a:\n    title_prefix: 'x '\n    hosts: [{host: a1}]\n",
            "aliases:\n  a:\n    title_prefix: none\n",
        )
        .unwrap();
        assert_eq!(c.title_prefix_for(c.alias("a"), None).value, "none");
        for (text, why) in [
            ("title_prefix: '{nope}: '\n", "unknown placeholder '{nope}'"),
            ("title_prefix: '{alias'\n", "unknown placeholder '{alias'"),
            ("title_prefix: ''\n", "found an empty string"),
            ("title_prefix: \"a\\tb\"\n", "control character"),
            (
                "aliases:\n  d:\n    - host: a\n      title_prefix: '{x}'\n",
                "title_prefix: unknown placeholder '{x}' (placeholders: {alias} {host} {user} {session}) (line 4)",
            ),
            (
                "aliases:\n  d:\n    title_prefix: [a]\n    hosts: [{host: a}]\n",
                "aliases.d: title_prefix: expected a name",
            ),
        ] {
            let e = load("", text).unwrap_err();
            assert!(e.contains(why), "{text:?}: {e}");
        }
        assert_eq!(
            parse_title_prefix("{{host}}").unwrap_err(),
            "unknown placeholder '{{host}' (placeholders: {alias} {host} {user} {session})"
        );
    }

    #[test]
    fn persist_at_every_level_and_reachability_interval() {
        let c = load("", "aliases:\n  a: [{host: a1}]\n").unwrap();
        assert!(!c.persist.value);
        assert_eq!(c.reachability_interval.value, Duration::from_secs(5));
        let c = load(
            "persist: true\nreachability_interval: 10s\n",
            "aliases:\n  a:\n    persist: false\n    reachability_interval: 1s\n    hosts:\n      - host: a1\n        persist: true\n      - host: a2\n",
        )
        .unwrap();
        let a = c.alias("a").unwrap();
        assert!(c.persist_for(Some(a), Some(&a.entries[0])).value);
        assert!(!c.persist_for(Some(a), Some(&a.entries[1])).value);
        assert!(!c.persist_for(Some(a), None).value);
        assert!(c.persist_for(None, None).value);
        assert_eq!(
            c.persist_for(Some(a), Some(&a.entries[0]))
                .origin
                .as_ref()
                .unwrap()
                .line,
            7
        );
        assert_eq!(
            c.reachability_interval_for(Some(a)).value,
            Duration::from_secs(1)
        );
        assert_eq!(
            c.reachability_interval_for(None).value,
            Duration::from_secs(10)
        );
        for (text, why) in [
            (
                "reachability_interval: 50ms\n",
                "'50ms' is too short: at least 100ms",
            ),
            ("reachability_interval: 2h\n", "expected a duration"),
            (
                "reachability_interval: 3601\n",
                "'3601' is too long: at most 3600s",
            ),
            ("persist: yes\n", "persist: expected true or false"),
            (
                "aliases:\n  d:\n    - host: a\n      persist: 1\n",
                "persist: expected true or false, found '1' (line 4)",
            ),
        ] {
            let e = load("", text).unwrap_err();
            assert!(e.contains(why), "{text:?}: {e}");
        }
        assert_eq!(
            parse_duration("0.1", MIN_REACHABILITY_INTERVAL, MAX_REACHABILITY_INTERVAL),
            Ok(Duration::from_millis(100))
        );
    }

    #[test]
    fn reachability_timeout_globally_and_per_alias() {
        let c = load("", "aliases:\n  a: [{host: a1}]\n").unwrap();
        assert_eq!(c.reachability_timeout.value, Duration::from_millis(500));
        assert_eq!(c.reachability_timeout.origin, None);
        let c = load(
            "reachability_timeout: 2s\naliases:\n  a:\n    reachability_timeout: 250ms\n    hosts: [{host: a1}]\n  b: [{host: b1}]\n",
            "reachability_timeout: 1.5\n",
        )
        .unwrap();
        // The local file's global value replaces the global file's; an
        // alias's own wins over both.
        assert_eq!(c.reachability_timeout.value, Duration::from_millis(1500));
        assert_eq!(c.reachability_timeout.origin.as_ref().unwrap().line, 1);
        let a = c.reachability_timeout_for(c.alias("a").unwrap());
        assert_eq!(a.value, Duration::from_millis(250));
        assert_eq!(a.origin.as_ref().unwrap().line, 4);
        let b = c.reachability_timeout_for(c.alias("b").unwrap());
        assert_eq!(b.value, Duration::from_millis(1500));
        // Set on an alias whose hosts are in the other file.
        let c = load(
            "aliases:\n  a: [{host: a1}]\n",
            "aliases:\n  a:\n    reachability_timeout: 3s\n",
        )
        .unwrap();
        let a = c.alias("a").unwrap();
        assert_eq!(c.reachability_timeout_for(a).value, Duration::from_secs(3));
        assert_eq!(a.entries.len(), 1);
    }

    #[test]
    fn durations_are_read_and_written() {
        for (text, ms) in [
            ("500ms", 500),
            ("0.5s", 500),
            ("0.5", 500),
            ("2s", 2000),
            ("2", 2000),
            ("1ms", 1),
            ("1.25 s", 1250),
            (" 60s ", 60_000),
            ("60000ms", 60_000),
        ] {
            assert_eq!(parse_timeout(text), Ok(Duration::from_millis(ms)), "{text}");
        }
        for (text, why) in [
            ("", "expected a duration"),
            ("ms", "expected a duration"),
            ("s", "expected a duration"),
            (".", "expected a duration"),
            ("-1s", "expected a duration"),
            ("1e3ms", "expected a duration"),
            ("1.2.3", "expected a duration"),
            ("inf", "expected a duration"),
            ("5m", "expected a duration"),
            ("0", "too short"),
            ("0.0001s", "too short"),
            ("61s", "too long: at most 60s"),
            ("99999999999999999999999", "too long"),
        ] {
            let e = parse_timeout(text).unwrap_err();
            assert!(e.contains(why), "{text}: {e}");
        }
        assert_eq!(format_timeout(Duration::from_millis(500)), "500ms");
        assert_eq!(format_timeout(Duration::from_millis(1500)), "1500ms");
        assert_eq!(format_timeout(Duration::from_secs(2)), "2s");
    }

    #[test]
    fn a_bad_reachability_timeout_names_the_file_and_line() {
        for (local, want) in [
            (
                "reachability_timeout: soon\n",
                ":1: reachability_timeout: expected a duration such as 500ms or 2s, found 'soon'",
            ),
            (
                "reachability_timeout: [1s]\n",
                ":1: reachability_timeout: expected a duration such as 500ms or 2s, found a list",
            ),
            (
                "aliases:\n  d:\n    reachability_timeout: 0ms\n    hosts: [{host: a}]\n",
                ":3: aliases.d: reachability_timeout: '0ms' is too short: at least 1ms",
            ),
        ] {
            let e = load("", local).unwrap_err();
            assert!(e.ends_with(want), "{local:?}: {e}");
        }
    }

    /// acs-9yv: `local_networks` on a host entry, in every form it is
    /// written -- including a single network with no list around it.
    #[test]
    fn local_networks_read_as_a_list_on_a_host_entry() {
        let net = |s: &str| LocalNet::parse(s).unwrap();
        let nets = |c: &Config, a: &str| c.alias(a).unwrap().entries[0].local_networks.clone();
        // A block sequence, a flow one, and one value with commas all read
        // the same.
        for text in [
            "aliases:\n  d:\n    - host: a\n      local_networks:\n        - 172.16.0.0/16\n        - fd00::/48\n",
            "aliases:\n  d:\n    - host: a\n      local_networks: [172.16.0.0/16, fd00::/48]\n",
            "aliases:\n  d:\n    - host: a\n      local_networks: 172.16.0.0/16, fd00::/48\n",
        ] {
            let c = load("", text).unwrap();
            assert_eq!(
                nets(&c, "d"),
                [net("172.16.0.0/16"), net("fd00::/48")],
                "{text:?}"
            );
        }
        // One network needs no list around it: a plain scalar is split on
        // commas, and a lone network has none. IPv6 bare is the case worth
        // pinning -- the address is mostly colons, which YAML gives no
        // meaning unless one is followed by a space.
        for (value, want) in [
            ("172.16.0.0/16", "172.16.0.0/16"),
            ("\"172.16.0.0/16\"", "172.16.0.0/16"),
            ("[172.16.0.0/16]", "172.16.0.0/16"),
            ("fd00::/48", "fd00::/48"),
            ("'fd00::/48'", "fd00::/48"),
            // The address need not be the network's own: the prefix decides.
            ("172.16.8.2/16", "172.16.0.0/16"),
        ] {
            let text = format!("aliases:\n  d:\n    - host: a\n      local_networks: {value}\n");
            let c = load("", &text).unwrap();
            // By the network, not by the address it was written with.
            let got: Vec<String> = nets(&c, "d").iter().map(|n| n.to_string()).collect();
            assert_eq!(got, [want], "{value:?}");
            assert!(nets(&c, "d")[0].contains(net(want).addr), "{value:?}");
        }
        // Each entry has its own; an empty value, and an empty list, set
        // none, as any setting's does.
        let c = load(
            "",
            "aliases:\n  d:\n    - host: a\n      local_networks: [172.16.0.0/16]\n    \
             - host: b\n      local_networks:\n    - host: c\n      local_networks: []\n    \
             - host: e\n",
        )
        .unwrap();
        let of = |i: usize| c.alias("d").unwrap().entries[i].local_networks.clone();
        assert_eq!(of(0), [net("172.16.0.0/16")]);
        for i in 1..4 {
            assert!(of(i).is_empty(), "entry {i}");
        }
        // The setting has no global or per-alias form any more (acs-9yv):
        // it names one entry, so it lives on that entry.
        assert!(setting("local_networks").is_none());
        assert!(HOST_KEYS.contains(&"local_networks"));
    }

    /// acs-odd: `local_forwards` globally and per alias, in every form it
    /// is written, and the precedence between them.
    #[test]
    fn local_forwards_read_globally_and_per_alias() {
        let for_ = |c: &Config, n: &str| c.local_forwards_for(Some(n)).value.clone();
        // A block sequence, a flow one, and one value with commas all read
        // the same. A `-L` spec has no comma in it, so splitting is safe.
        for text in [
            "local_forwards:\n  - 8080:localhost:80\n  - 5432:db:5432\n",
            "local_forwards: [8080:localhost:80, 5432:db:5432]\n",
            "local_forwards: 8080:localhost:80, 5432:db:5432\n",
        ] {
            let c = load("", text).unwrap();
            assert_eq!(
                c.local_forwards.value,
                ["8080:localhost:80", "5432:db:5432"],
                "{text:?}"
            );
            assert!(c.local_forwards.origin.is_some(), "{text:?}");
            // A plain host, and an alias with no list of its own, take it.
            assert_eq!(for_(&c, "box"), ["8080:localhost:80", "5432:db:5432"]);
        }
        // One forward needs no list around it, quoted or not: the colons
        // are only YAML's when one is followed by a space.
        for value in [
            "8080:localhost:80",
            "\"8080:localhost:80\"",
            "[8080:localhost:80]",
        ] {
            let c = load("", &format!("local_forwards: {value}\n")).unwrap();
            assert_eq!(c.local_forwards.value, ["8080:localhost:80"], "{value:?}");
        }
        // The alias's own list replaces the global one, `user@` and all…
        let src = "local_forwards: [8080:localhost:80]\n\
                   aliases:\n  \
                     db:\n    local_forwards: 5432:db.internal:5432\n    hosts: [{host: a}]\n  \
                     quiet:\n    local_forwards: none\n    hosts: [{host: b}]\n  \
                     empty:\n    local_forwards: []\n    hosts: [{host: c}]\n  \
                     plain:\n    - host: d\n";
        let c = load("", src).unwrap();
        assert_eq!(for_(&c, "db"), ["5432:db.internal:5432"]);
        assert_eq!(for_(&c, "me@db"), ["5432:db.internal:5432"]);
        // … and `none`, like the empty list, is a setting: it says no
        // forward at all, over the global one.
        for a in ["quiet", "empty"] {
            assert!(for_(&c, a).is_empty(), "{a}");
            assert!(c.alias(a).unwrap().local_forwards.is_some(), "{a}");
        }
        // An alias that sets none of its own falls back to the global list.
        assert_eq!(for_(&c, "plain"), ["8080:localhost:80"]);
        assert!(c.alias("plain").unwrap().local_forwards.is_none());
        // No name at all (a `acs list` over every alias) is the global one.
        assert_eq!(
            c.local_forwards_for(None).value,
            ["8080:localhost:80".to_string()]
        );

        // An empty value sets nothing, globally and on an alias, as any
        // setting's does — unlike `none`, which sets the empty list.
        let c = load(
            "local_forwards: [8080:localhost:80]\n",
            "local_forwards:\naliases:\n  d:\n    local_forwards:\n    hosts: [{host: a}]\n",
        )
        .unwrap();
        assert_eq!(c.local_forwards.value, ["8080:localhost:80"]);
        assert!(c.alias("d").unwrap().local_forwards.is_none());
        assert_eq!(for_(&c, "d"), ["8080:localhost:80"]);

        // The local file replaces the global list rather than adding to it.
        let c = load(
            "local_forwards: [8080:localhost:80]\n",
            "local_forwards: [9000:localhost:9000]\n",
        )
        .unwrap();
        assert_eq!(c.local_forwards.value, ["9000:localhost:9000"]);
        assert!(c
            .local_forwards
            .origin
            .unwrap()
            .file
            .ends_with("local.yaml"));

        // It is a setting of its own at both levels, and never a host
        // entry's: a forward belongs to the session, not to one address.
        let d = setting("local_forwards").unwrap();
        assert!(d.global.is_some() && d.alias.is_some());
        assert_eq!(d.kind, Kind::Forwards);
        assert!(!HOST_KEYS.contains(&"local_forwards"));
    }

    /// acs-odd: a bad spec is refused **when the file is read**, by the very
    /// checker `-L` uses (`ssh::check_local_forward`), so it never reaches
    /// ssh to be complained about on every dial of a reconnect loop. The
    /// error names the file and the line, like any other configuration one.
    #[test]
    fn a_bad_local_forward_is_a_config_error_naming_the_line() {
        let cases = [
            (
                "local_forwards: [8080:localhost]\n",
                "local.yaml:1: local_forwards: bad -L '8080:localhost': want 3 or 4 colon-separated fields, not 2",
            ),
            (
                "local_forwards: eighty:localhost:80\n",
                "local.yaml:1: local_forwards: bad -L 'eighty:localhost:80': port 'eighty' is not a number",
            ),
            // A block list points at the item's own line, not the key's.
            (
                "local_forwards:\n  - 8080:localhost:80\n  - 0:localhost:80\n",
                "local.yaml:1: local_forwards: bad -L '0:localhost:80': port '0' is not a number from 1 to 65535 — want [bind_address:]port:host:hostport, as ssh spells it (a unix socket needs -o LocalForward=… instead) (line 3)",
            ),
            (
                "local_forwards: {a: b}\n",
                "local.yaml:1: local_forwards: expected a list of forwards such as [8080:localhost:80], found a mapping",
            ),
            (
                "aliases:\n  d:\n    local_forwards: [8080:localhost]\n    hosts: [{host: a}]\n",
                "local.yaml:3: aliases.d: local_forwards: bad -L '8080:localhost'",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      local_forwards: [8080:localhost:80]\n",
                "aliases.d: unknown key 'local_forwards' in a host entry",
            ),
        ];
        for (src, want) in cases {
            let e = load("", src).unwrap_err();
            assert!(e.contains(want), "{src:?}:\n  got  {e}\n  want {want}");
        }
        // And the global file is checked the same way.
        let e = load("local_forwards: [8080:localhost]\n", "").unwrap_err();
        assert!(e.contains("global.yaml:1: local_forwards: bad -L"), "{e}");
    }

    #[test]
    fn a_bad_global_file_is_an_error_too() {
        let e = load("install_on_remote: nope\n", "").unwrap_err();
        assert!(e.contains("global.yaml:1:"), "{e}");
    }

    /// An entry's or alias's knock: its sequence and timing, `none` as
    /// `-`, unset as nothing at all.
    fn knock_of(k: &Option<Setting<Option<Knock>>>) -> Option<String> {
        k.as_ref().map(|s| match &s.value {
            Some(k) => format!(
                "{k} {}/{}{}",
                format_timeout(k.delay),
                format_timeout(k.wait),
                k.host
                    .as_ref()
                    .map(|h| format!(" @{h}"))
                    .unwrap_or_default()
            ),
            None => "-".into(),
        })
    }

    const KNOCKS: &str = "\
aliases:
  gated:
    - host: gated.lan
    - host: gated.example.com
      knock: 7000,8000:udp,9000
  lab:
    knock:
      sequence: 7000, 8000:udp, 9000
      delay: 100ms
      wait: 500ms
    hosts:
      - host: lab1.example.com
      - host: lab2.example.com
        knock: none
      - host: lab3.example.com
        knock:
          sequence: 1,2
      - host: lab4.example.com
        knock:
  behind-bastion:
    - host: inner.internal
      knock:
        sequence: 7000,8000,9000
        host: bastion.example.com
";

    #[test]
    fn knock_on_entries_and_aliases_in_both_forms() {
        let c = load("", KNOCKS).unwrap();
        let gated = c.alias("gated").unwrap();
        assert_eq!(gated.knock, None);
        assert_eq!(knock_of(&gated.entries[0].knock), None);
        assert_eq!(
            knock_of(&gated.entries[1].knock).as_deref(),
            Some("7000,8000:udp,9000 50ms/200ms")
        );
        let at = gated.entries[1].knock.as_ref().unwrap().origin.clone();
        assert_eq!(at.unwrap().line, 5);
        let lab = c.alias("lab").unwrap();
        assert_eq!(
            knock_of(&lab.knock).as_deref(),
            Some("7000,8000:udp,9000 100ms/500ms")
        );
        let entries: Vec<_> = lab.entries.iter().map(|e| knock_of(&e.knock)).collect();
        assert_eq!(
            entries,
            [
                None,
                Some("-".into()),
                // Replaced whole: the alias's 100ms and 500ms are not merged in.
                Some("1,2 50ms/200ms".into()),
                // An empty value sets nothing: the alias's applies.
                None,
            ]
        );
        assert_eq!(
            knock_of(&c.alias("behind-bastion").unwrap().entries[0].knock).as_deref(),
            Some("7000,8000,9000 50ms/200ms @bastion.example.com")
        );
        assert!(HOST_KEYS.contains(&KNOCK));
        assert!(setting(KNOCK).is_none(), "not a global setting");
    }

    #[test]
    fn the_local_files_knock_replaces_the_global_ones() {
        let g = "aliases:\n  lab:\n    knock: {sequence: \"1,2,3\", wait: 1s}\n    hosts: [{host: lab1}]\n";
        // Whole, never key by key: the global wait does not survive.
        let c = load(g, "aliases:\n  lab:\n    knock: {sequence: \"4,5\"}\n").unwrap();
        let lab = c.alias("lab").unwrap();
        assert_eq!(knock_of(&lab.knock).as_deref(), Some("4,5 50ms/200ms"));
        assert!(lab
            .knock
            .as_ref()
            .unwrap()
            .origin
            .as_ref()
            .unwrap()
            .file
            .ends_with("local.yaml"));
        // `none` in the local file drops the global knock.
        let c = load(g, "aliases:\n  lab:\n    knock: none\n").unwrap();
        assert_eq!(
            knock_of(&c.alias("lab").unwrap().knock).as_deref(),
            Some("-")
        );
        // An empty one, or none at all, leaves it.
        for l in [
            "aliases:\n  lab:\n    knock:\n",
            "aliases:\n  lab:\n    persist: true\n",
        ] {
            let c = load(g, l).unwrap();
            assert_eq!(
                knock_of(&c.alias("lab").unwrap().knock).as_deref(),
                Some("1,2,3 50ms/1s"),
                "{l}"
            );
        }
    }

    #[test]
    fn knock_errors_name_the_file_and_line() {
        let cases: &[(&str, &str)] = &[
            (
                "aliases:\n  d:\n    - host: a\n      knock: 7000,,9000\n",
                ":3: aliases.d: knock: '7000,,9000': knock 2 is empty (line 4)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      knock: [7000, 8000]\n",
                ":3: aliases.d: knock: expected a sequence such as 7000,8000:udp,9000, or a mapping of sequence, delay, wait, host, found a list (line 4)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      knock:\n        sequence: 7000\n        pause: 1s\n",
                ":3: aliases.d: knock: unknown key 'pause' (a knock takes sequence, delay, wait, host) (line 6)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      knock:\n        sequence: 7000\n        delay: 6s\n",
                ":3: aliases.d: knock: delay: '6s' is too long: at most 5s (line 6)",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      knock:\n        wait: 1s\n",
                "aliases.d: knock: a knock mapping needs 'sequence: <ports>'",
            ),
            (
                "aliases:\n  d:\n    - host: a\n      knock:\n        sequence: 7000\n        host: me@b\n",
                ":3: aliases.d: knock: host: bad knock host 'me@b' (a host name or address, no '@') (line 6)",
            ),
            (
                "aliases:\n  d:\n    knock:\n      sequence: 7000:sctp\n    hosts: [a]\n",
                ":4: aliases.d: knock: sequence: '7000:sctp': 'sctp' is not tcp or udp",
            ),
            (
                "aliases:\n  d:\n    knock: 0\n    hosts: [a]\n",
                ":3: aliases.d: knock: '0': '0' is not a port from 1 to 65535",
            ),
            (
                "aliases:\n  d:\n    knock:\n      sequence: 1,2,3,4,5\n      delay: 5s\n    hosts: [a]\n",
                "aliases.d: knock: '1,2,3,4,5': 5 knocks 5s apart take 20s, more than knockd's 15s seq_timeout",
            ),
            // Not a global setting (decision 5).
            ("knock: 7000\n", ":1: unknown setting 'knock'"),
        ];
        for (src, want) in cases {
            let e = load("", src).unwrap_err();
            assert!(e.contains(want), "{src:?}:\n  got  {e}\n  want {want}");
        }
    }

    #[test]
    fn paths_follow_xdg() {
        // Read the environment only; the process-wide variables are not set
        // here, since tests run in parallel.
        let p = local_path();
        assert!(p.ends_with("acs/config.yaml"), "{}", p.display());
        if let Some(p) = local_file() {
            assert!(p.is_absolute(), "{}", p.display());
        }
        assert!(global_path().ends_with("config.yaml"));
    }

    #[test]
    fn each_file_is_followed_by_its_local_overlay() {
        assert_eq!(
            overlay(Path::new("/etc/acs/config.yaml")),
            PathBuf::from("/etc/acs/config.local.yaml")
        );
        assert_eq!(
            overlay(Path::new("/t/global.yaml")),
            PathBuf::from("/t/global.local.yaml")
        );
        assert_eq!(
            overlay(Path::new("/t/acsrc")),
            PathBuf::from("/t/acsrc.local")
        );
        // The order the client reads them in.
        let f = super::files();
        assert_eq!(f[0], global_path());
        assert_eq!(f[1], overlay(&global_path()));
        if let Some(l) = local_file() {
            assert_eq!(f[2..], [l.clone(), overlay(&l)]);
        } else {
            assert_eq!(f.len(), 2);
        }
    }

    /// acs-o3v6: config.local.yaml overlays config.yaml by the same rules
    /// as the local file the global one — present or absent, scalars
    /// replaced, aliases merged, hosts concatenated.
    #[test]
    fn config_local_yaml_overlays_config_yaml() {
        let dir = TempDir::new();
        let base = dir.path().join("config.yaml");
        let local = overlay(&base);
        let files = [base.clone(), local.clone()];
        std::fs::write(
            &base,
            "install_on_remote: false\nupdate_check: false\naliases:\n  dev:\n    - host: a\n  ops:\n    - host: o\n",
        )
        .unwrap();

        // Absent: config.yaml alone.
        let c = Config::load_files(&files).unwrap();
        assert!(!c.install_on_remote.value);
        assert_eq!(c.files, std::slice::from_ref(&base));
        assert_eq!(hosts(&c, "dev"), ["a/true"]);

        // Present: its scalars win, its hosts follow config.yaml's, and
        // what it does not name is left as config.yaml has it.
        std::fs::write(
            &local,
            "install_on_remote: true\naliases:\n  dev:\n    - host: b\n  box:\n    - host: x\n",
        )
        .unwrap();
        let c = Config::load_files(&files).unwrap();
        assert!(c.install_on_remote.value);
        let o = c.install_on_remote.origin.as_ref().unwrap();
        assert_eq!((o.file.as_path(), o.line), (local.as_path(), 1));
        assert!(!c.update_check.value);
        assert_eq!(c.update_check.origin.as_ref().unwrap().file, base);
        assert_eq!(hosts(&c, "dev"), ["a/true", "b/true"]);
        assert_eq!(c.alias("dev").unwrap().entries[1].origin.file, local);
        assert_eq!(hosts(&c, "ops"), ["o/true"]);
        assert_eq!(hosts(&c, "box"), ["x/true"]);
        assert_eq!(c.files, [base, local.clone()]);

        // An error in it names it.
        std::fs::write(&local, "install_on_remote: maybe\n").unwrap();
        let e = Config::load_files(&files).unwrap_err();
        assert!(e.contains("config.local.yaml:1"), "{e}");
    }
}
