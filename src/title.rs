//! The window-title prefix (acs-1ncw, DESIGN §5.4): a string such as
//! `{alias}: ` written in front of every window title the program sets with
//! `OSC 0` or `OSC 2`, and in front of the titles acs sets itself — the
//! outage title and the one put back after a reconnect.
//!
//! The prefix is streamed: [`crate::modes::ModeObserver::observe_until`]
//! stops right after the `ESC ] 0 ;` or `ESC ] 2 ;` that opens a title, the
//! client writes the prefix there, and the rest of the title follows as the
//! program wrote it. Nothing is buffered, so a title split across frames is
//! prefixed all the same. `OSC 1` (the icon name) is left alone.
//!
//! Where it comes from: `ACS_TITLE_PREFIX`, then the `title_prefix` of the
//! alias's entry in use, the alias's, the global one (DESIGN §7.2). `none`
//! is no prefix, and is the default.

use crate::cli::Connection;
use crate::config::NO_TITLE_PREFIX;

/// A prefix in force for a session: its template and what the
/// placeholders stand for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitlePrefix {
    template: String,
    alias: Option<String>,
    host: String,
    user: Option<String>,
}

impl TitlePrefix {
    /// The prefix for `conn`, or `None` when none is set.
    pub fn for_connection(conn: &Connection) -> Option<TitlePrefix> {
        TitlePrefix::choose(std::env::var("ACS_TITLE_PREFIX").ok().as_deref(), conn)
    }

    /// [`TitlePrefix::for_connection`] with the environment's value given:
    /// a non-empty one is over every file.
    fn choose(env: Option<&str>, conn: &Connection) -> Option<TitlePrefix> {
        let template = match env.filter(|v| !v.is_empty()) {
            Some(v) => v.to_string(),
            None => {
                let alias = crate::client::alias_of(conn);
                let entry = alias.zip(conn.entry).and_then(|(a, i)| a.entries.get(i));
                conn.config.title_prefix_for(alias, entry).value.clone()
            }
        };
        if template == NO_TITLE_PREFIX {
            return None;
        }
        let mut p = TitlePrefix {
            template,
            alias: None,
            host: String::new(),
            user: None,
        };
        p.update(conn);
        Some(p)
    }

    /// Take the placeholders' values from `conn` again: an alias is
    /// resolved again before every redial, and may land on another host.
    pub fn update(&mut self, conn: &Connection) {
        let (user, host) = crate::alias::split_user(&conn.transport.destination);
        self.alias = conn
            .alias
            .as_deref()
            .map(|a| crate::alias::split_user(a).1.to_string());
        self.host = host.to_string();
        self.user = user.map(str::to_string);
    }

    /// The prefix as written to the terminal: the placeholders filled in
    /// — `{alias}` is the host when there is no alias, `{user}` the login
    /// name the destination names (empty when `~/.ssh/config` decides),
    /// `{session}` empty until the session is known — and every control
    /// character left out, since one would end the title it is written
    /// into. A `{…}` that names no placeholder (only `ACS_TITLE_PREFIX`
    /// can hold one: a file's is refused) stays as it is.
    pub fn render(&self, session: Option<&str>) -> Vec<u8> {
        let mut out = String::new();
        let mut rest = self.template.as_str();
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let value = after.find('}').and_then(|close| {
                let v = match &after[..close] {
                    "alias" => self.alias.as_deref().unwrap_or(&self.host),
                    "host" => &self.host,
                    "user" => self.user.as_deref().unwrap_or(""),
                    "session" => session.unwrap_or(""),
                    _ => return None,
                };
                Some((v, close))
            });
            match value {
                Some((v, close)) => {
                    out.push_str(v);
                    rest = &after[close + 1..];
                }
                None => {
                    out.push('{');
                    rest = after;
                }
            }
        }
        out.push_str(rest);
        out.retain(|c| !c.is_control());
        out.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::ssh::Transport;
    use std::path::Path;

    fn conn(yaml: &str, dest: &str, alias: Option<&str>, entry: Option<usize>) -> Connection {
        let mut c = Connection::new(Transport::new(dest), 0);
        let doc = crate::yaml::parse(yaml).unwrap();
        let mut config = Config::default();
        config.apply(Path::new("c"), &doc.root).unwrap();
        c.config = config;
        c.alias = alias.map(str::to_string);
        c.entry = entry;
        c
    }

    fn rendered(env: Option<&str>, c: &Connection, session: Option<&str>) -> Option<String> {
        TitlePrefix::choose(env, c).map(|p| String::from_utf8(p.render(session)).unwrap())
    }

    #[test]
    fn off_by_default_and_none_turns_it_off() {
        let c = conn("", "h", None, None);
        assert_eq!(rendered(None, &c, None), None);
        assert_eq!(rendered(Some(""), &c, None), None);
        assert_eq!(rendered(Some("none"), &c, None), None);
        let c = conn("title_prefix: 'x: '\n", "h", None, None);
        assert_eq!(rendered(None, &c, None).as_deref(), Some("x: "));
        // The environment is over every file, `none` too.
        assert_eq!(rendered(Some("none"), &c, None), None);
        assert_eq!(rendered(Some("e "), &c, None).as_deref(), Some("e "));
    }

    #[test]
    fn the_entry_is_over_the_alias_over_the_global_setting() {
        let yaml = "title_prefix: 'g: '\naliases:\n  lab:\n    title_prefix: '{alias}: '\n    hosts:\n      - host: a\n        title_prefix: none\n      - host: b\n        title_prefix: '{host}! '\n      - host: c\n  web:\n    - host: w\n";
        let p = |dest, alias, entry| rendered(None, &conn(yaml, dest, alias, entry), None);
        assert_eq!(p("a", Some("lab"), Some(0)), None);
        assert_eq!(p("b", Some("lab"), Some(1)).as_deref(), Some("b! "));
        assert_eq!(p("c", Some("lab"), Some(2)).as_deref(), Some("lab: "));
        assert_eq!(p("w", Some("web"), Some(0)).as_deref(), Some("g: "));
        assert_eq!(p("plain", None, None).as_deref(), Some("g: "));
    }

    #[test]
    fn placeholders_are_filled_in() {
        let t = "[{user}@{host} {alias}/{session}] ";
        let c = conn(
            "aliases:\n  lab:\n    - host: a\n",
            "me@a.lan",
            Some("you@lab"),
            Some(0),
        );
        assert_eq!(
            rendered(Some(t), &c, Some("main")).as_deref(),
            Some("[me@a.lan lab/main] ")
        );
        // A bare `acs host`: the alias is the host, the user unknown, the
        // session not yet known.
        let c = conn("", "box", None, None);
        assert_eq!(rendered(Some(t), &c, None).as_deref(), Some("[@box box/] "));
        // Not a placeholder, an unclosed brace, and control characters.
        assert_eq!(
            rendered(Some("{x}{ho\x1bst\x07"), &c, None).as_deref(),
            Some("{x}{host")
        );
    }

    #[test]
    fn update_follows_the_host_a_redial_chose() {
        let mut c = conn("", "a.lan", Some("lab"), None);
        let mut p = TitlePrefix::choose(Some("{host}: "), &c).unwrap();
        assert_eq!(p.render(None), b"a.lan: ");
        c.transport.destination = "b.lan".into();
        p.update(&c);
        assert_eq!(p.render(None), b"b.lan: ");
    }
}
