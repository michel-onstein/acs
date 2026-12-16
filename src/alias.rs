//! Host aliases (DESIGN §7.3): `acs [user@]<alias>` connects to the first of
//! the alias's configured hosts that answers a ping, or that is not checked.
//! The hosts are pinged at once, and their rank decides: local first, then
//! `prefer: true`, then the configured order. An entry is local either
//! because the host resolves onto a network this machine's interfaces are
//! on (`prefer_local_network`) or because this machine is on one of the
//! entry's own `local_networks` (acs-9yv). Under `-v` every entry of the
//! alias accounts for itself, the ones the choice never reached included
//! (acs-qis). With `reachability_tcp` a host is checked by connecting to
//! the ssh port `ssh -G` names for it instead of a ping (acs-fbes).

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::alias_memory::Memory;
use crate::config::{format_timeout, Alias, Config, HostEntry};
use crate::knock::Knock;
use crate::netmatch::{self, LocalNet, Network};

/// Whether a host answers a ping within the deadline given. Shared with the
/// threads that ping an alias's hosts at once.
pub type Reachable = dyn Fn(&str, Duration) -> bool + Send + Sync;

/// Why an entry is ranked as local — the two directions the match can run
/// (DESIGN §7.3). Both name the network to report; neither exempts the
/// host from its ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Local {
    /// `prefer_local_network`: the host resolves onto a network this
    /// machine's interfaces are on.
    Host(LocalNet),
    /// `local_networks` on the entry: one of this machine's own addresses
    /// is on one of them (acs-9yv).
    Caller(LocalNet),
}

/// What the alias is ranked by when locality is looked at at all: this
/// machine's networks (and, for `prefer_local_network`, a resolver).
struct Locality {
    network: Network,
    /// `prefer_local_network`: resolve each host too, and match its
    /// addresses against this machine's networks. Off, nothing is resolved
    /// and the rank is known before any ping.
    by_host: bool,
}

/// The entry `name` stands for: `Ok(None)` if it is not an alias, the chosen
/// entry otherwise, and an error naming every host tried when none answers.
///
/// `user@<alias>` goes through the alias as that user: the chosen entry's
/// `user` is the given one, whatever the entry says. An entry without a
/// `user` or an `identity_file` takes the alias's. `reachable` pings one host; `network`
/// gives this machine's networks and a resolver, asked only when the alias
/// has `prefer_local_network` or one of its entries has `local_networks`;
/// `log` receives why each entry was taken or skipped.
pub fn resolve(
    name: &str,
    config: &Config,
    reachable: Arc<Reachable>,
    network: &dyn Fn() -> Network,
    log: &mut dyn FnMut(String),
) -> Result<Option<HostEntry>, String> {
    let ssh = [crate::ssh::program()];
    resolve_remembering(name, config, reachable, network, None, &ssh, None, log)
}

/// [`resolve`], with the entry used last on these networks taken as soon
/// as it answers its own ping (acs-zpj, DESIGN §7.3): `memory` says which
/// that was and is told the choice made, for the next time. `ssh` is what
/// `reachability_tcp`'s `ssh -G` runs: the program, then the command
/// line's own ssh options (acs-nhrq). `knock` is the command line's
/// `--knock`, which replaces the configured knock that a `reachability_tcp`
/// probe sends first (KNOCK_DESIGN §6.1).
#[allow(clippy::too_many_arguments)]
pub fn resolve_remembering(
    name: &str,
    config: &Config,
    reachable: Arc<Reachable>,
    network: &dyn Fn() -> Network,
    memory: Option<&Memory>,
    ssh: &[OsString],
    knock: Option<&Option<Knock>>,
    log: &mut dyn FnMut(String),
) -> Result<Option<HostEntry>, String> {
    let (user, alias_name) = split_user(name);
    let Some(alias) = config.alias(alias_name) else {
        return Ok(None);
    };
    // The jump host first (acs-s9hl): `tunnel_via`'s alias is resolved as
    // `acs <via>` would be, pings and all, so a redial after a network
    // change picks the jump host afresh.
    config.tunnel_chain(alias_name)?;
    let through = match &alias.tunnel_via {
        Some(via) => {
            // Never `None`: `tunnel_chain` found the alias.
            let Some(jump) = resolve_remembering(
                &via.value,
                config,
                Arc::clone(&reachable),
                network,
                memory,
                ssh,
                knock,
                log,
            )?
            else {
                return Ok(None);
            };
            let hop = jump_hop(&jump);
            // The jump host is this machine (acs-ios4): going through it
            // would ssh back into ourselves, so the alias is dialled as if
            // it had no `tunnel_via`. Only a first hop can be dropped.
            if jump.jump.is_none() && is_this_machine(&jump.host, config, alias, network) {
                log(format!(
                    "{name}: {hop} is this machine, not tunnelling through {}",
                    via.value
                ));
                None
            } else {
                log(format!(
                    "{name}: tunnelling through {hop} (tunnel_via {}, {})",
                    via.value,
                    via.origin.clone().unwrap_or_default()
                ));
                let chain = match jump.jump {
                    Some(before) => format!("{before},{hop}"),
                    None => hop,
                };
                Some(chain)
            }
        }
        None => None,
    };
    if let Some(u) = user {
        log(format!("{name}: logging in as {u}, from the command line"));
    }
    let timeout = config.reachability_timeout_for(alias).value;
    // This machine's own addresses are needed either way; only
    // `prefer_local_network` also resolves the hosts' names — not for a
    // tunnelled alias, whose names are the jump host's to resolve.
    let by_host = config.prefer_local_network_for(alias).value && through.is_none();
    let by_caller = alias.entries.iter().any(|e| !e.local_networks.is_empty());
    let locality = (by_host || by_caller)
        .then(network)
        .filter(|n| !n.local.is_empty())
        .map(|network| Locality { network, by_host });
    // Nothing is pinged behind a jump, so there is no wait to remember.
    let memory = memory.filter(|_| through.is_none()).map(|m| Remembered {
        memory: m.clone(),
        alias: alias_name.to_string(),
    });
    let how = How {
        timeout,
        reachable,
        tcp: config
            .reachability_tcp_for(alias)
            .value
            .then(|| ssh.to_vec()),
        locality,
        memory,
        knock: knock.cloned(),
        via: through.is_some(),
    };
    let mut chosen = pick(name, alias, user, how, log)?;
    chosen.jump = through;
    Ok(Some(chosen))
}

/// Whether `host` is this machine: one of the addresses it resolves to,
/// within the alias's `reachability_timeout`, is loopback or one of this
/// machine's own (acs-ios4).
fn is_this_machine(
    host: &str,
    config: &Config,
    alias: &Alias,
    network: &dyn Fn() -> Network,
) -> bool {
    let n = network();
    let timeout = config.reachability_timeout_for(alias).value;
    (n.resolve)(host, timeout)
        .iter()
        .any(|a| a.is_loopback() || n.local.iter().any(|l| l.addr == *a))
}

/// A chosen entry as one hop of ssh's `-J`: `[user@]host`, an IPv6
/// literal in brackets so its colons are not read as a port.
fn jump_hop(e: &HostEntry) -> String {
    let host = match e.host.contains(':') {
        true => format!("[{}]", e.host),
        false => e.host.clone(),
    };
    match &e.user {
        Some(u) => format!("{u}@{host}"),
        None => host,
    }
}

/// `user@host` as its login name and host, split at the last `@` as ssh
/// does; a name without one (or with an empty user) has no login name.
pub fn split_user(name: &str) -> (Option<&str>, &str) {
    match name.rsplit_once('@') {
        Some((u, h)) if !u.is_empty() => (Some(u), h),
        _ => (None, name),
    }
}

/// How an alias is resolved, besides the alias itself.
struct How {
    timeout: Duration,
    reachable: Arc<Reachable>,
    /// `reachability_tcp`: the ssh program and options whose `-G` names
    /// each host's port, to connect to instead of pinging.
    tcp: Option<Vec<OsString>>,
    locality: Option<Locality>,
    memory: Option<Remembered>,
    /// The command line's knock, over every entry's (KNOCK_DESIGN §6.2).
    knock: Option<Option<Knock>>,
    /// `tunnel_via` is set (acs-s9hl): the hosts are reached through it,
    /// so none is checked from here and the first in rank is taken.
    via: bool,
}

/// Where the choice is remembered, and under which alias name — the alias
/// itself, whoever logs in.
#[derive(Clone)]
struct Remembered {
    memory: Memory,
    alias: String,
}

impl Remembered {
    /// Record that `ranked[k]` was chosen: remembered when it is not the
    /// first in rank, since only then is there a wait to save; forgotten
    /// when it is, so the next connection walks the rank as usual.
    fn record(&self, entries: &[HostEntry], ranked: &[usize], k: usize) -> std::io::Result<()> {
        let host = (k > 0).then(|| entries[ranked[k]].host.as_str());
        self.memory.remember(&self.alias, host)
    }
}

/// How a host was checked, for the `-v` lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    Ping,
    /// A TCP connect to this port (`reachability_tcp`), after this many
    /// knocks (KNOCK_DESIGN §6.1), or none.
    Port(u16, usize),
    /// Pinged after all: ssh reaches it through a ProxyJump or a
    /// ProxyCommand, so there is no port of its own to connect to.
    Proxied,
    /// `ssh -G` named no port in time.
    NoPort,
}

impl By {
    /// What the host answered, or did not, as a `-v` line says it.
    fn says(self) -> String {
        match self {
            By::Ping => "ping".into(),
            By::Port(p, 0) => format!("on port {p}"),
            By::Port(p, n) => format!("on port {p}, knocked first ({n} knocks)"),
            By::Proxied => "ping (ssh reaches it through a proxy)".into(),
            By::NoPort => "on its ssh port (ssh -G named none)".into(),
        }
    }
}

/// One host's answer: whether it answered, and how it was checked.
type Answer = (bool, By);

/// Whether an answer came, and was yes.
fn up(a: Option<Answer>) -> bool {
    a.is_some_and(|(up, _)| up)
}

/// The checks' answers as they come in: `(entry, answer)`.
type Answers = mpsc::Receiver<(usize, Answer)>;

/// The entry to use. The entries are ranked ([`rank`]); every checked host
/// that could be chosen is pinged at once, and the k-th ranked host is taken
/// as soon as it has answered and every one ranked before it has not — what
/// trying them one after another would choose, in at most one `timeout`.
/// With `locality.by_host`, the host names are resolved meanwhile, by the
/// same deadline, to rank the hosts on this machine's networks first; every
/// checked host is pinged then, since the rank is known only once they are.
/// A caller-side `local_networks` needs no lookup, so that rank is known
/// before anything is pinged.
///
/// With a `memory` naming an entry used last on these networks, that entry
/// is taken as soon as it answers, the others not waited for; the usual
/// choice is still made from the same pings, by the same deadline, on a
/// thread of its own, and remembered for the next time (acs-zpj). When it
/// does not answer, the walk goes on as without it, within the same
/// deadline.
fn pick(
    name: &str,
    alias: &Alias,
    user: Option<&str>,
    how: How,
    log: &mut dyn FnMut(String),
) -> Result<HostEntry, String> {
    let How {
        timeout,
        reachable,
        tcp,
        locality,
        memory,
        knock,
        via,
    } = how;
    let entries: Vec<HostEntry> = alias
        .entries
        .iter()
        .map(|e| HostEntry {
            // The command line's, else the entry's, else the alias's.
            user: user
                .map(String::from)
                .or_else(|| e.user.clone())
                .or_else(|| alias.user.as_ref().map(|u| u.value.clone())),
            identity_file: e
                .identity_file
                .clone()
                .or_else(|| alias.identity_file.clone()),
            // The entry's knock whole, else the alias's; `none` on the
            // entry stays, and drops the alias's (KNOCK_DESIGN §6.1).
            knock: e.knock.clone().or_else(|| alias.knock.clone()),
            // Behind a jump a ping from here says nothing about the host.
            reachability_check: e.reachability_check && !via,
            ..e.clone()
        })
        .collect();
    // Why an unchecked entry is taken unchecked, for the `-v` lines.
    let off = match via {
        true => "reached through tunnel_via, so not checked from here",
        false => "reachability_check is off",
    };
    // What each entry knocks before its TCP probe: the command line's,
    // else its own (KNOCK_DESIGN §6.1).
    let knocks: Vec<Option<Knock>> = entries
        .iter()
        .map(|e| match &knock {
            Some(k) => k.clone(),
            None => e.knock.as_ref().and_then(|s| s.value.clone()),
        })
        .collect();
    // A knocked probe has its knock's delays and wait on top (§4.3).
    let knocking = match tcp {
        Some(_) => knocks.iter().flatten().map(Knock::duration).max(),
        None => None,
    };
    let deadline = Instant::now() + timeout + knocking.unwrap_or_default();
    let (tx, rx) = mpsc::channel();
    let ping = |i: usize| {
        let (tx, host, reachable) = (tx.clone(), entries[i].host.clone(), Arc::clone(&reachable));
        let (tcp, dest, knock) = (tcp.clone(), entries[i].destination(), knocks[i].clone());
        // Not joined: once a host is chosen nobody waits for the others,
        // whose checks give up at the deadline by themselves.
        std::thread::spawn(move || {
            let answer = match &tcp {
                Some(ssh) => probe_port(ssh, &host, &dest, knock.as_ref(), &*reachable, timeout),
                None => (reachable(&host, timeout), By::Ping),
            };
            let _ = tx.send((i, answer));
        });
    };
    // What a check says when no answer came by the deadline.
    let unanswered = match tcp {
        Some(_) => "on its ssh port",
        None => "ping",
    };
    // Caller-side first: it is this machine's own addresses against each
    // entry's networks, so it costs no lookup and no wait.
    let mut on_net: Vec<Option<Local>> = match &locality {
        Some(l) => caller_side(&entries, &l.network),
        None => vec![None; entries.len()],
    };
    let by_host = locality.as_ref().is_some_and(|l| l.by_host);
    // Without host-side matching the rank is already known, and only the
    // hosts that could be chosen are pinged; with it, every checked host
    // is, since the rank is known only once the names resolve.
    let known = (!by_host).then(|| rank(&entries, &on_net));
    let pinged: Vec<usize> = match &known {
        Some(ranked) => candidates(&entries, ranked),
        None => (0..entries.len()).collect(),
    };
    pinged
        .into_iter()
        .filter(|&i| entries[i].reachability_check)
        .for_each(ping);
    drop(tx);
    // The entry used last on these networks, while it is still one of the
    // alias's and could be chosen at all. One ranked first is taken as
    // soon as it answers anyway, so the memory changes nothing for it.
    let last = memory
        .as_ref()
        .and_then(|m| m.memory.recall(&m.alias))
        .and_then(|h| entries.iter().position(|e| e.host == h))
        .filter(|&r| match &known {
            Some(ranked) => candidates(&entries, ranked)[1..].contains(&r),
            // Host-side matching leaves the rank unknown: take the memory
            // only where it would beat every unchecked entry even if the
            // resolver put both on a local network, since the walk takes
            // an unchecked entry outright where it is reached.
            None => entries.iter().enumerate().all(|(u, o)| {
                o.reachability_check || u == r || (!entries[r].prefer, r) < (!o.prefer, u)
            }),
        });
    let mut answered = vec![None; entries.len()];
    if let (Some(r), Some(m)) = (last, &memory) {
        let e = &entries[r];
        log(format!(
            "{name}: {} was used last on these networks",
            e.host
        ));
        let taken = !e.reachability_check || {
            wait_for(r, &mut answered, &rx, deadline);
            up(answered[r])
        };
        if taken {
            let dest = e.destination();
            match answered[r] {
                Some((_, by)) => log(format!(
                    "{name}: {} answers {}, using {dest}",
                    e.host,
                    by.says()
                )),
                None => log(format!(
                    "{name}: using {dest} (reachability_check is off, {})",
                    e.origin
                )),
            }
            // Every entry accounts for itself (acs-qis), in rank order
            // where the rank is known yet.
            let others = known
                .clone()
                .unwrap_or_else(|| (0..entries.len()).collect());
            for i in others.into_iter().filter(|&i| i != r) {
                log(format!(
                    "{name}: {} not waited for: {} was used last on these networks",
                    entries[i].host, e.host
                ));
            }
            let chosen = e.clone();
            let confirm = Confirm {
                memory: m.clone(),
                entries,
                on_net,
                locality,
                answers: rx,
                answered,
                deadline,
            };
            std::thread::spawn(move || confirm.run());
            return Ok(chosen);
        }
    }
    let ranked = match (known, &locality) {
        (Some(ranked), _) => ranked,
        (None, Some(l)) => {
            locate(&mut on_net, &entries, &l.network, deadline);
            rank(&entries, &on_net)
        }
        (None, None) => rank(&entries, &on_net),
    };
    for (e, local) in entries.iter().zip(&on_net) {
        match local {
            Some(Local::Host(net)) => {
                log(format!("{name}: {} is on the local network {net}", e.host))
            }
            Some(Local::Caller(net)) => log(format!(
                "{name}: this machine is on {net}, so {} is local",
                e.host
            )),
            None => {}
        }
    }
    let order = candidates(&entries, &ranked);
    let walk = Walk {
        entries: &entries,
        on_net: &on_net,
        answers: &rx,
        deadline,
        timeout,
        unanswered,
        off,
    };
    let (chosen, tried) = walk.run(name, &order, &mut answered, log);
    // Nothing answered: every entry was tried and has its line already, and
    // the error names them all. What is remembered stays: nothing answered
    // in its place.
    let Some(k) = chosen else {
        return Err(format!(
            "no host for '{name}' is reachable (tried {})",
            tried.join(", ")
        ));
    };
    untried(
        name,
        &entries,
        &ranked,
        k,
        unchecked(&entries, &ranked),
        log,
    );
    if let Some(m) = &memory {
        if let Err(err) = m.record(&entries, &ranked, k) {
            log(format!(
                "{name}: cannot remember the choice in {}: {err}",
                m.memory.path().display()
            ));
        }
    }
    Ok(entries[ranked[k]].clone())
}

/// The first unchecked entry in the rank: it is taken as soon as it is
/// reached, so nothing ranked after it can ever be chosen.
fn unchecked(entries: &[HostEntry], order: &[usize]) -> Option<usize> {
    order.iter().position(|&i| !entries[i].reachability_check)
}

/// The entries that could be chosen: nothing ranked after an unchecked
/// host can be, so nothing there is pinged.
fn candidates(entries: &[HostEntry], order: &[usize]) -> Vec<usize> {
    match unchecked(entries, order) {
        Some(p) => order[..=p].to_vec(),
        None => order.to_vec(),
    }
}

/// Collect answers until entry `i` has one or the deadline passes. An
/// answer after the deadline counts as none.
fn wait_for(i: usize, answered: &mut [Option<Answer>], answers: &Answers, deadline: Instant) {
    while answered[i].is_none() {
        let left = deadline.saturating_duration_since(Instant::now());
        match answers.recv_timeout(left) {
            Ok((j, up)) => answered[j] = Some(up),
            Err(_) => break,
        }
    }
}

/// What walking the rank reads.
struct Walk<'a> {
    entries: &'a [HostEntry],
    on_net: &'a [Option<Local>],
    answers: &'a Answers,
    deadline: Instant,
    timeout: Duration,
    /// What a host that gave no answer by the deadline did not answer.
    unanswered: &'static str,
    /// Why an unchecked entry is not checked.
    off: &'static str,
}

impl Walk<'_> {
    /// Walk `order`, taking the first entry that is unchecked or has
    /// answered once every one before it has not: its position in `order`,
    /// and the hosts tried and passed over on the way.
    fn run(
        &self,
        name: &str,
        order: &[usize],
        answered: &mut [Option<Answer>],
        log: &mut dyn FnMut(String),
    ) -> (Option<usize>, Vec<String>) {
        let mut tried = Vec::new();
        for (k, &i) in order.iter().enumerate() {
            let e = &self.entries[i];
            let dest = e.destination();
            let mut why: Vec<String> = Vec::new();
            match self.on_net[i] {
                Some(Local::Host(net)) => why.push(format!("on {net}")),
                Some(Local::Caller(net)) => why.push(format!("this machine is on {net}")),
                None => {}
            }
            if e.prefer {
                why.push("preferred".into());
            }
            if !e.reachability_check {
                why.insert(0, self.off.into());
                why.push(e.origin.to_string());
                log(format!("{name}: using {dest} ({})", why.join(", ")));
                return (Some(k), tried);
            }
            wait_for(i, answered, self.answers, self.deadline);
            let says = answered[i].map_or_else(|| self.unanswered.into(), |(_, by)| by.says());
            if up(answered[i]) {
                let why = match why.is_empty() {
                    true => String::new(),
                    false => format!(" ({})", why.join(", ")),
                };
                log(format!(
                    "{name}: {} answers {says}, using {dest}{why}",
                    e.host
                ));
                return (Some(k), tried);
            }
            log(format!(
                "{name}: {} does not answer {says} within {}",
                e.host,
                format_timeout(self.timeout)
            ));
            tried.push(e.host.clone());
        }
        (None, tried)
    }
}

/// After the remembered entry was taken, what the usual choice needs: the
/// same pings, by the same deadline.
struct Confirm {
    memory: Remembered,
    entries: Vec<HostEntry>,
    on_net: Vec<Option<Local>>,
    locality: Option<Locality>,
    answers: Answers,
    answered: Vec<Option<Answer>>,
    deadline: Instant,
}

impl Confirm {
    /// Make the usual choice and remember it — so a higher-ranked host
    /// that answers again is the one the next connection waits for. Run on
    /// a thread of its own, which the connection does not wait for; a
    /// process that ends first leaves the memory as it was.
    fn run(mut self) {
        if let Some(l) = self.locality.as_ref().filter(|l| l.by_host) {
            locate(&mut self.on_net, &self.entries, &l.network, self.deadline);
        }
        let ranked = rank(&self.entries, &self.on_net);
        let order = candidates(&self.entries, &ranked);
        let walk = Walk {
            entries: &self.entries,
            on_net: &self.on_net,
            answers: &self.answers,
            deadline: self.deadline,
            timeout: Duration::ZERO,
            unanswered: "",
            off: "",
        };
        if let (Some(k), _) = walk.run("", &order, &mut self.answered, &mut |_| {}) {
            let _ = self.memory.record(&self.entries, &ranked, k);
        }
    }
}

/// The entries the choice never reached, each with why — the rest of the
/// rank once `ranked[k]` was taken (acs-qis). They come after the "using"
/// line, in rank order, so the whole account reads as the walk that made
/// it. An entry ranked behind an unchecked one that did not itself win was
/// out of the running before any ping, which is the reason worth giving;
/// the others were simply beaten to it.
fn untried(
    name: &str,
    entries: &[HostEntry],
    ranked: &[usize],
    k: usize,
    unchecked: Option<usize>,
    log: &mut dyn FnMut(String),
) {
    for (j, &i) in ranked.iter().enumerate().skip(k + 1) {
        let why = match unchecked {
            Some(p) if j > p && p != k => format!(
                "it is listed after {}, whose reachability_check is off",
                entries[ranked[p]].host
            ),
            _ => format!("{} was chosen first", entries[ranked[k]].host),
        };
        log(format!("{name}: {} not tried: {why}", entries[i].host));
    }
}

/// Each entry whose `local_networks` one of this machine's own addresses
/// falls in (acs-9yv) — the caller-side direction, which needs no name
/// resolution at all. The network reported is the first of the entry's own
/// that matches, so several are taken in configured order.
fn caller_side(entries: &[HostEntry], network: &Network) -> Vec<Option<Local>> {
    let mine: Vec<IpAddr> = network.local.iter().map(|n| n.addr).collect();
    entries
        .iter()
        .map(|e| netmatch::matching(&e.local_networks, &mine).map(Local::Caller))
        .collect()
}

/// The local network each entry's host is on, where it is on one
/// (`prefer_local_network`): every name resolved at once by `network`'s
/// resolver, those not resolved by `deadline` counting as on none. A host
/// match overrides a caller-side one already in `on_net`, being the
/// statement about the host itself.
fn locate(
    on_net: &mut [Option<Local>],
    entries: &[HostEntry],
    network: &Network,
    deadline: Instant,
) {
    let (tx, rx) = mpsc::channel();
    let left = deadline.saturating_duration_since(Instant::now());
    for (i, e) in entries.iter().enumerate() {
        let (tx, host, resolve) = (tx.clone(), e.host.clone(), Arc::clone(&network.resolve));
        std::thread::spawn(move || {
            let _ = tx.send((i, resolve(&host, left)));
        });
    }
    drop(tx);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((i, addrs)) => {
                if let Some(net) = netmatch::matching(&network.local, &addrs) {
                    on_net[i] = Some(Local::Host(net));
                }
            }
            Err(_) => break,
        }
    }
}

/// The indices of `entries` in the order they are tried: the local ones
/// (`on_net`, empty for none — whichever direction made them local) first,
/// then those with `prefer: true`, then the rest — each group in configured
/// order.
fn rank(entries: &[HostEntry], on_net: &[Option<Local>]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| {
        let local = on_net.get(i).is_some_and(|n| n.is_some());
        (!local, !entries[i].prefer)
    });
    order
}

/// An alias's entries in the order they are tried when no local network is
/// looked at (DESIGN §7.3): those with `prefer: true` first, then the rest,
/// each in configured order.
pub fn ranked(entries: &[HostEntry]) -> Vec<&HostEntry> {
    rank(entries, &[])
        .into_iter()
        .map(|i| &entries[i])
        .collect()
}

/// What macOS `ping` exits with when it cannot resolve the host — which it
/// says for every IPv6 address, being IPv4-only (`EX_NOHOST`).
const NO_HOST: i32 = 68;

/// Ping `host` once, waiting at most `deadline` for the answer (`ACS_PING`
/// names the program, `ACS_PING6` the IPv6 one).
pub fn ping(host: &str, deadline: Duration) -> bool {
    let prog = crate::sys::env_nonempty("ACS_PING").unwrap_or_else(|| "ping".into());
    match ping_with(&prog, host, deadline) {
        Some(0) => true,
        // macOS ping is IPv4-only: an IPv6 literal, or a name with only
        // AAAA records, is "cannot resolve" to it. ping6 does those, and
        // takes no timeout flag — our own deadline kills it (acs-4pv).
        // Linux ping is dual-stack and never exits this way.
        Some(NO_HOST) => {
            let prog6 = crate::sys::env_nonempty("ACS_PING6").unwrap_or_else(|| "ping6".into());
            run_ping(&prog6, &["-c", "1", "--", host], deadline) == Some(0)
        }
        _ => false,
    }
}

/// One ping with the usual arguments; the exit code, or `None` when it had
/// to be killed at the deadline or could not be run.
fn ping_with(prog: &OsStr, host: &str, deadline: Duration) -> Option<i32> {
    // One packet. The deadline is acs's own, to the millisecond: macOS -t
    // and BusyBox -W take whole seconds, and iputils -W fractions only in
    // newer releases. The one given to ping, a second or more past it, is a
    // backstop should acs not get to kill it.
    let flag = if cfg!(target_os = "macos") {
        "-t"
    } else {
        "-W"
    };
    let backstop = (deadline.as_secs() + 2).to_string();
    run_ping(prog, &["-c", "1", flag, &backstop, "--", host], deadline)
}

fn run_ping(prog: &OsStr, args: &[&str], deadline: Duration) -> Option<i32> {
    let mut c = Command::new(prog);
    c.args(args).stdout(Stdio::null());
    run_until(c, deadline).map(|(code, _)| code)
}

/// Run `c` for at most `deadline`: its exit code and what it wrote to its
/// stdout when that is piped, or `None` when it had to be killed at the
/// deadline or could not be run.
pub(crate) fn run_until(mut c: Command, deadline: Duration) -> Option<(i32, Vec<u8>)> {
    c.stdin(Stdio::null()).stderr(Stdio::null());
    // Spawned apart from waited for: several threads ping at once.
    let Ok(mut child) = crate::sys::spawn(&mut c) else {
        return None;
    };
    let end = Instant::now() + deadline;
    // Read as it comes, so a full pipe cannot hold the child up.
    let out = child.stdout.take().map(|mut pipe| {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = pipe.read_to_end(&mut v);
            let _ = tx.send(v);
        });
        rx
    });
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let left = end.saturating_duration_since(Instant::now());
                let out = out.map(|rx| rx.recv_timeout(left).unwrap_or_default());
                return Some((status.code().unwrap_or(-1), out.unwrap_or_default()));
            }
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Check `host` by connecting to the port ssh dials for `dest` (`ssh -G`,
/// run with `ssh`: the program, then the command line's options, which
/// change the port as they change the dial) — or, when ssh reaches it
/// through a proxy, by `ping`.
/// `ssh -G`, the name's lookup and the connect all share `deadline`, as
/// one ping has it (acs-fbes). The connection is closed at once.
///
/// With a `knock`, the port is knocked open first, since without it the
/// probe could never connect (KNOCK_DESIGN §6.1); the dial that follows
/// within 2 s reuses that knock (§3.4). The knock's own delays and wait
/// are added to the deadline.
fn probe_port(
    ssh: &[OsString],
    host: &str,
    dest: &str,
    knock: Option<&Knock>,
    ping: &Reachable,
    deadline: Duration,
) -> Answer {
    let mut end = Instant::now() + deadline;
    match crate::ssh::Route::read(&ssh[0], &ssh[1..], dest, deadline) {
        Some(r) if r.proxied => {
            let left = end.saturating_duration_since(Instant::now());
            (ping(host, left), By::Proxied)
        }
        Some(r) => {
            let (Some(name), Some(port)) = (&r.hostname, r.port) else {
                return (false, By::NoPort);
            };
            let mut knocks = 0;
            if let Some(k) = knock {
                let left = end.saturating_duration_since(Instant::now());
                let knocked = crate::knock::before_dial(k, dest, Some(&r), left, &mut |_| {});
                end += k.duration();
                if knocked.is_err() {
                    return (false, By::Port(port, 0));
                }
                knocks = k.sequence.len();
            }
            (connects(name, port, end), By::Port(port, knocks))
        }
        _ => (false, By::NoPort),
    }
}

/// Whether a TCP connection to `port` on any of `name`'s addresses is made
/// before `end`. The addresses are tried at once, the first to connect
/// deciding.
fn connects(name: &str, port: u16, end: Instant) -> bool {
    let left = || end.saturating_duration_since(Instant::now());
    let (tx, rx) = mpsc::channel();
    for ip in netmatch::resolve(name, left()) {
        let (tx, t) = (tx.clone(), left());
        std::thread::spawn(move || {
            let addr = SocketAddr::new(ip, port);
            let ok = !t.is_zero() && TcpStream::connect_timeout(&addr, t).is_ok();
            let _ = tx.send(ok);
        });
    }
    drop(tx);
    loop {
        match rx.recv_timeout(left()) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::sync::Mutex;

    /// No local network and no resolver: what the aliases without
    /// `prefer_local_network` never ask for.
    fn no_network() -> Network {
        Network {
            local: Vec::new(),
            resolve: Arc::new(|_: &str, _: Duration| Vec::new()),
        }
    }

    fn config(yaml: &str) -> Config {
        let dir = TempDir::new();
        let f = dir.path().join("c.yaml");
        std::fs::write(&f, yaml).unwrap();
        Config::load_files(&[f]).unwrap()
    }

    const TWO: &str = "\
aliases:
  devbox:
    - host: devbox.lan
    - host: devbox.example.com
      user: me
  lab:
    - host: lab1
    - host: lab2
      reachability_check: false
    - host: lab3
";

    /// A fake ping: each host answers (`true`) or not after its delay in
    /// milliseconds, and every host asked about is recorded with the
    /// deadline it was given.
    struct Fake {
        hosts: Vec<(String, u64, bool)>,
        asked: Mutex<Vec<(String, Duration)>>,
    }

    impl Fake {
        fn new(hosts: &[(&str, u64, bool)]) -> Arc<Fake> {
            Arc::new(Fake {
                hosts: hosts
                    .iter()
                    .map(|&(h, ms, up)| (h.to_string(), ms, up))
                    .collect(),
                asked: Mutex::new(Vec::new()),
            })
        }

        fn up(up: &[&str]) -> Arc<Fake> {
            Fake::new(&up.iter().map(|&h| (h, 0, true)).collect::<Vec<_>>())
        }

        /// The closure for `resolve`.
        fn reachable(self: &Arc<Fake>) -> Arc<Reachable> {
            let f = Arc::clone(self);
            Arc::new(move |h: &str, deadline| {
                f.asked.lock().unwrap().push((h.to_string(), deadline));
                match f.hosts.iter().find(|(name, ..)| name == h) {
                    Some(&(_, ms, up)) => {
                        std::thread::sleep(Duration::from_millis(ms));
                        up
                    }
                    None => false,
                }
            })
        }

        /// Every host asked about, sorted, once every ping has returned.
        fn pinged(self: &Arc<Fake>) -> Vec<String> {
            // The pinging threads each hold the closure, which holds `self`.
            let end = Instant::now() + Duration::from_secs(10);
            while Arc::strong_count(self) > 1 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut v: Vec<String> = self
                .asked
                .lock()
                .unwrap()
                .iter()
                .map(|a| a.0.clone())
                .collect();
            v.sort();
            v
        }
    }

    /// Resolve with `up` as the hosts that answer; returns the chosen
    /// destination, the hosts pinged (sorted), and the log.
    fn run(name: &str, up: &[&str]) -> (Result<Option<String>, String>, Vec<String>, Vec<String>) {
        let c = config(TWO);
        let fake = Fake::up(up);
        let mut log = Vec::new();
        let r = resolve(name, &c, fake.reachable(), &no_network, &mut |m| {
            log.push(m)
        });
        (r.map(|e| e.map(|e| e.destination())), fake.pinged(), log)
    }

    /// Resolve `name` in `yaml` against `fake`; returns the chosen
    /// destination, the log, and how long it took.
    fn timed(
        yaml: &str,
        name: &str,
        fake: &Arc<Fake>,
    ) -> (Result<String, String>, Vec<String>, Duration) {
        let c = config(yaml);
        let mut log = Vec::new();
        let start = Instant::now();
        let r = resolve(name, &c, fake.reachable(), &no_network, &mut |m| {
            log.push(m)
        });
        let took = start.elapsed();
        (r.map(|e| e.unwrap().destination()), log, took)
    }

    const ABC: &str = "\
aliases:
  abc:
    - host: a
    - host: b
    - host: c
";

    #[test]
    fn a_name_that_is_not_an_alias_is_left_alone() {
        for name in ["other", "me@other", "@devbox", "devbox@"] {
            let (r, pinged, log) = run(name, &[]);
            assert_eq!(r, Ok(None), "{name}");
            assert!(pinged.is_empty(), "{name}");
            assert!(log.is_empty(), "{name}");
        }
    }

    #[test]
    fn a_login_name_is_split_at_the_last_at() {
        assert_eq!(split_user("devbox"), (None, "devbox"));
        assert_eq!(split_user("me@devbox"), (Some("me"), "devbox"));
        assert_eq!(split_user("me@corp@devbox"), (Some("me@corp"), "devbox"));
        assert_eq!(split_user("@devbox"), (None, "@devbox"));
    }

    #[test]
    fn user_at_alias_logs_in_as_that_user_on_the_first_host() {
        let (r, pinged, log) = run("you@devbox", &["devbox.lan"]);
        assert_eq!(r, Ok(Some("you@devbox.lan".into())));
        assert_eq!(pinged, ["devbox.example.com", "devbox.lan"]);
        assert_eq!(
            log,
            [
                "you@devbox: logging in as you, from the command line",
                "you@devbox: devbox.lan answers ping, using you@devbox.lan",
                "you@devbox: devbox.example.com not tried: devbox.lan was chosen first",
            ]
        );
    }

    #[test]
    fn user_at_alias_replaces_the_fallback_hosts_own_user() {
        let (r, pinged, _) = run("you@devbox", &["devbox.example.com"]);
        assert_eq!(r, Ok(Some("you@devbox.example.com".into())));
        assert_eq!(pinged, ["devbox.example.com", "devbox.lan"]);
        let (r, _, _) = run("you@lab", &[]);
        assert_eq!(r, Ok(Some("you@lab2".into())));
        let (r, _, _) = run("you@devbox", &[]);
        assert_eq!(
            r,
            Err(
                "no host for 'you@devbox' is reachable (tried devbox.lan, devbox.example.com)"
                    .into()
            )
        );
    }

    #[test]
    fn the_first_host_that_answers_is_used() {
        let (r, pinged, log) = run("devbox", &["devbox.lan", "devbox.example.com"]);
        assert_eq!(r, Ok(Some("devbox.lan".into())));
        // Both were pinged, at once; the configured order decides.
        assert_eq!(pinged, ["devbox.example.com", "devbox.lan"]);
        assert_eq!(
            log,
            [
                "devbox: devbox.lan answers ping, using devbox.lan",
                "devbox: devbox.example.com not tried: devbox.lan was chosen first",
            ]
        );
    }

    #[test]
    fn falls_back_to_the_next_host_with_its_user() {
        let (r, pinged, log) = run("devbox", &["devbox.example.com"]);
        assert_eq!(r, Ok(Some("me@devbox.example.com".into())));
        assert_eq!(pinged, ["devbox.example.com", "devbox.lan"]);
        assert_eq!(
            log[0],
            "devbox: devbox.lan does not answer ping within 500ms"
        );
        assert!(log[1].ends_with("using me@devbox.example.com"), "{log:?}");
    }

    #[test]
    fn an_unchecked_host_is_taken_without_a_ping() {
        let (r, pinged, log) = run("lab", &[]);
        assert_eq!(r, Ok(Some("lab2".into())));
        assert_eq!(pinged, ["lab1"]);
        assert!(
            log[1].starts_with("lab: using lab2 (reachability_check is off, "),
            "{log:?}"
        );
    }

    #[test]
    fn an_entry_without_a_key_takes_the_aliass() {
        let c = config(
            "\
aliases:
  devbox:
    identity_file: ~/.ssh/id_alias
    hosts:
      - host: devbox.lan
        identity_file: ~/.ssh/id_lan
      - host: devbox.example.com
  plain:
    - host: plain.lan
",
        );
        let key = |name: &str, up: &[&str]| {
            resolve(name, &c, Fake::up(up).reachable(), &no_network, &mut |_| {})
                .unwrap()
                .unwrap()
                .identity_file
                .map(|s| format!("{}:{}", s.value, s.origin.unwrap().line))
        };
        // The entry's own key beats the alias's; the fallback has none and
        // takes the alias's, whoever logs in.
        assert_eq!(
            key("devbox", &["devbox.lan"]).as_deref(),
            Some("~/.ssh/id_lan:6")
        );
        assert_eq!(
            key("devbox", &["devbox.example.com"]).as_deref(),
            Some("~/.ssh/id_alias:3")
        );
        assert_eq!(
            key("you@devbox", &["devbox.example.com"]).as_deref(),
            Some("~/.ssh/id_alias:3")
        );
        assert_eq!(key("plain", &["plain.lan"]), None);
    }

    /// acs-h4p4: `user@alias` over the entry's `user` over the alias's.
    #[test]
    fn an_entry_without_a_user_takes_the_aliass() {
        let c = config(
            "\
aliases:
  devbox:
    user: svc
    hosts:
      - host: devbox.lan
        user: me
      - host: devbox.example.com
  plain:
    - host: plain.lan
",
        );
        let dest = |name: &str, up: &[&str]| {
            let f = Fake::up(up).reachable();
            let e = resolve(name, &c, f, &no_network, &mut |_| {});
            e.unwrap().unwrap().destination()
        };
        // The entry's own user beats the alias's.
        assert_eq!(dest("devbox", &["devbox.lan"]), "me@devbox.lan");
        // The fallback names none and takes the alias's.
        assert_eq!(
            dest("devbox", &["devbox.example.com"]),
            "svc@devbox.example.com"
        );
        // The command line's beats both.
        assert_eq!(dest("you@devbox", &["devbox.lan"]), "you@devbox.lan");
        assert_eq!(
            dest("you@devbox", &["devbox.example.com"]),
            "you@devbox.example.com"
        );
        // Without any, ssh's own configuration decides.
        assert_eq!(dest("plain", &["plain.lan"]), "plain.lan");
    }

    #[test]
    fn an_entry_without_a_knock_takes_the_aliass_and_none_drops_it() {
        let c = config(
            "\
aliases:
  lab:
    knock:
      sequence: 1,2,3
      wait: 1s
    hosts:
      - host: lab1
      - host: lab2
        knock: none
      - host: lab3
        knock: {sequence: \"4,5\"}
  plain:
    - host: plain.lan
",
        );
        let knock = |up: &str| {
            let name = if up == "plain.lan" { "plain" } else { "lab" };
            resolve(
                name,
                &c,
                Fake::up(&[up]).reachable(),
                &no_network,
                &mut |_| {},
            )
            .unwrap()
            .unwrap()
            .knock
            .map(|s| s.value.map(|k| format!("{k} {:?}", k.wait)))
        };
        assert_eq!(knock("lab1"), Some(Some("1,2,3 1s".into())));
        assert_eq!(knock("lab2"), Some(None));
        // The entry's mapping is whole: the alias's 1s wait is not merged.
        assert_eq!(knock("lab3"), Some(Some("4,5 200ms".into())));
        assert_eq!(knock("plain.lan"), None);
    }

    #[test]
    fn none_reachable_names_every_host_tried() {
        let (r, pinged, _) = run("devbox", &[]);
        assert_eq!(
            r,
            Err("no host for 'devbox' is reachable (tried devbox.lan, devbox.example.com)".into())
        );
        assert_eq!(pinged.len(), 2);
    }

    #[test]
    fn a_later_host_answering_first_does_not_beat_an_earlier_one_in_time() {
        // b answers at once, a after 150ms: a is first in the list and
        // answers within the deadline, so a it is.
        let fake = Fake::new(&[("a", 150, true), ("b", 0, true), ("c", 0, true)]);
        let (r, log, took) = timed(ABC, "abc", &fake);
        assert_eq!(r, Ok("a".into()));
        assert_eq!(
            log,
            [
                "abc: a answers ping, using a",
                "abc: b not tried: a was chosen first",
                "abc: c not tried: a was chosen first",
            ]
        );
        assert!(took >= Duration::from_millis(150), "{took:?}");
        // And b, answering, is taken over a c that answered first.
        let fake = Fake::new(&[("a", 0, false), ("b", 150, true), ("c", 0, true)]);
        let (r, log, _) = timed(ABC, "abc", &fake);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(
            log,
            [
                "abc: a does not answer ping within 500ms",
                "abc: b answers ping, using b",
                "abc: c not tried: b was chosen first",
            ]
        );
    }

    #[test]
    fn the_hosts_are_pinged_at_once() {
        // One after another, three 300ms pings take 900ms.
        let fake = Fake::new(&[("a", 300, false), ("b", 300, false), ("c", 300, true)]);
        let (r, _, took) = timed(&format!("reachability_timeout: 2s\n{ABC}"), "abc", &fake);
        assert_eq!(r, Ok("c".into()));
        assert!(took < Duration::from_millis(700), "{took:?}");
        assert_eq!(fake.pinged(), ["a", "b", "c"]);
    }

    #[test]
    fn an_answer_after_the_deadline_counts_as_none() {
        let yaml = format!("reachability_timeout: 100ms\n{ABC}");
        let fake = Fake::new(&[("a", 2000, true), ("b", 0, true)]);
        let (r, log, took) = timed(&yaml, "abc", &fake);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(log[0], "abc: a does not answer ping within 100ms");
        assert!(took < Duration::from_millis(1000), "{took:?}");
        // Nothing answering in time takes one deadline, not one per host.
        let fake = Fake::new(&[("a", 2000, true), ("b", 2000, true), ("c", 2000, true)]);
        let (r, _, took) = timed(&yaml, "abc", &fake);
        assert_eq!(
            r,
            Err("no host for 'abc' is reachable (tried a, b, c)".into())
        );
        assert!(took < Duration::from_millis(1000), "{took:?}");
    }

    /// acs-o96: hosts `a`, `b`, `c` with `prefer: true` on the ones named.
    fn preferring(preferred: &[&str], unchecked: &[&str]) -> String {
        let mut yaml = String::from("aliases:\n  abc:\n");
        for h in ["a", "b", "c"] {
            yaml.push_str(&format!("    - host: {h}\n"));
            if preferred.contains(&h) {
                yaml.push_str("      prefer: true\n");
            }
            if unchecked.contains(&h) {
                yaml.push_str("      reachability_check: false\n");
            }
        }
        yaml
    }

    #[test]
    fn a_preferred_host_beats_an_earlier_one_that_answered_first() {
        // a answers at once, c (preferred) after 150ms: c it is.
        let fake = Fake::new(&[("a", 0, true), ("b", 0, true), ("c", 150, true)]);
        let (r, log, _) = timed(&preferring(&["c"], &[]), "abc", &fake);
        assert_eq!(r, Ok("c".into()));
        assert_eq!(
            log,
            [
                "abc: c answers ping, using c (preferred)",
                "abc: a not tried: c was chosen first",
                "abc: b not tried: c was chosen first",
            ]
        );
        // A preferred host that does not answer: the configured order.
        let fake = Fake::new(&[("a", 0, false), ("b", 0, true), ("c", 0, false)]);
        let (r, log, _) = timed(&preferring(&["c"], &[]), "abc", &fake);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(
            log,
            [
                "abc: c does not answer ping within 500ms",
                "abc: a does not answer ping within 500ms",
                "abc: b answers ping, using b",
            ]
        );
        // The rank is walked to its end: nothing is left after b.
        // None answering: every host named, the preferred first.
        let fake = Fake::new(&[]);
        let (r, _, _) = timed(&preferring(&["b"], &[]), "abc", &fake);
        assert_eq!(
            r,
            Err("no host for 'abc' is reachable (tried b, a, c)".into())
        );
    }

    #[test]
    fn several_preferred_hosts_go_by_order_and_an_unchecked_one_wins_outright() {
        // b and c preferred and both answering: b, the first of them.
        let fake = Fake::new(&[("a", 0, true), ("b", 100, true), ("c", 0, true)]);
        let (r, _, _) = timed(&preferring(&["b", "c"], &[]), "abc", &fake);
        assert_eq!(r, Ok("b".into()));
        // b down: c, still ahead of a.
        let fake = Fake::new(&[("a", 0, true), ("b", 0, false), ("c", 0, true)]);
        let (r, _, _) = timed(&preferring(&["b", "c"], &[]), "abc", &fake);
        assert_eq!(r, Ok("c".into()));
        // A preferred host that is never pinged is used at once: nothing is
        // pinged at all.
        let fake = Fake::new(&[("a", 0, true)]);
        let (r, log, _) = timed(&preferring(&["c"], &["c"]), "abc", &fake);
        assert_eq!(r, Ok("c".into()));
        assert!(
            log[0].starts_with("abc: using c (reachability_check is off, preferred, "),
            "{log:?}"
        );
        assert!(fake.pinged().is_empty(), "{:?}", fake.pinged());
        // Ranked: preferred first, each group in configured order.
        let c = config(&preferring(&["b", "c"], &[]));
        let ranked: Vec<&str> = ranked(&c.alias("abc").unwrap().entries)
            .iter()
            .map(|e| e.host.as_str())
            .collect();
        assert_eq!(ranked, ["b", "c", "a"]);
    }

    // ---- every entry accounts for itself (acs-qis) -------------------------

    #[test]
    fn the_entries_ranked_after_the_chosen_one_say_who_beat_them() {
        let yaml = "\
aliases:
  devbox:
    - host: devbox.lan
    - host: devbox.vpn
    - host: devbox.example.com
";
        let fake = Fake::up(&["devbox.vpn", "devbox.example.com"]);
        let (r, log, _) = timed(yaml, "devbox", &fake);
        assert_eq!(r, Ok("devbox.vpn".into()));
        assert_eq!(
            log,
            [
                "devbox: devbox.lan does not answer ping within 500ms",
                "devbox: devbox.vpn answers ping, using devbox.vpn",
                "devbox: devbox.example.com not tried: devbox.vpn was chosen first",
            ]
        );
    }

    #[test]
    fn an_entry_behind_an_unchecked_one_says_it_was_never_in_the_running() {
        // a answers, so b (unchecked) was merely beaten to it -- but c
        // could not have been chosen however the pings had gone.
        let yaml = preferring(&[], &["b"]);
        let (r, log, _) = timed(&yaml, "abc", &Fake::up(&["a", "c"]));
        assert_eq!(r, Ok("a".into()));
        assert_eq!(
            log,
            [
                "abc: a answers ping, using a",
                "abc: b not tried: a was chosen first",
                "abc: c not tried: it is listed after b, whose reachability_check is off",
            ]
        );
        // a down: b is taken unpinged, and c was beaten by it.
        let (r, log, _) = timed(&yaml, "abc", &Fake::up(&["c"]));
        assert_eq!(r, Ok("b".into()));
        assert_eq!(log[0], "abc: a does not answer ping within 500ms");
        assert!(
            log[1].starts_with("abc: using b (reachability_check is off, "),
            "{log:?}"
        );
        assert_eq!(log[2], "abc: c not tried: b was chosen first");
        assert_eq!(log.len(), 3, "{log:?}");
    }

    #[test]
    fn nothing_answering_tries_every_entry_and_adds_no_line() {
        // The failure path is unchanged: each entry is reached, so each
        // already says why, and the error names them all.
        let (r, log, _) = timed(ABC, "abc", &Fake::new(&[]));
        assert_eq!(
            r,
            Err("no host for 'abc' is reachable (tried a, b, c)".into())
        );
        assert_eq!(
            log,
            [
                "abc: a does not answer ping within 500ms",
                "abc: b does not answer ping within 500ms",
                "abc: c does not answer ping within 500ms",
            ]
        );
    }

    // ---- the entry used last on these networks (acs-zpj) -------------------

    /// A memory in `dir` for a machine on `nets`.
    fn memory_at(dir: &TempDir, nets: &[&str]) -> Memory {
        let nets: Vec<LocalNet> = nets.iter().map(|n| LocalNet::parse(n).unwrap()).collect();
        Memory::new(dir.path().join("acs/aliases"), &nets).unwrap()
    }

    const HOME: &[&str] = &["192.168.1.5/24"];

    /// [`timed`], remembering in `memory`.
    fn remembering(
        yaml: &str,
        name: &str,
        fake: &Arc<Fake>,
        memory: &Memory,
    ) -> (Result<String, String>, Vec<String>, Duration) {
        let c = config(yaml);
        let mut log = Vec::new();
        let start = Instant::now();
        let r = resolve_remembering(
            name,
            &c,
            fake.reachable(),
            &no_network,
            Some(memory),
            &[crate::ssh::program()],
            None,
            &mut |m| log.push(m),
        );
        let took = start.elapsed();
        (r.map(|e| e.unwrap().destination()), log, took)
    }

    /// Wait for the memory to say `want` for `alias`: the confirmation
    /// after a remembered entry was taken writes on a thread of its own.
    fn wait_recall(memory: &Memory, alias: &str, want: Option<&str>) {
        let end = Instant::now() + Duration::from_secs(10);
        while memory.recall(alias).as_deref() != want {
            assert!(
                Instant::now() < end,
                "{alias} recalls {:?}, want {want:?}",
                memory.recall(alias)
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// a never answers in time, b at once: the deadline is what a
    /// connection pays, every time, without the memory.
    fn a_down_b_up() -> Arc<Fake> {
        Fake::new(&[("a", 5000, true), ("b", 0, true), ("c", 0, true)])
    }

    fn abc_within(deadline: &str) -> String {
        format!("reachability_timeout: {deadline}\n{ABC}")
    }

    #[test]
    fn the_entry_used_last_here_is_taken_without_waiting_for_a_higher_one() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        let yaml = abc_within("1500ms");
        // The first time: a is waited for, and b, the one chosen, is
        // remembered.
        let (r, log, took) = remembering(&yaml, "abc", &a_down_b_up(), &home);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(log[0], "abc: a does not answer ping within 1500ms");
        assert!(took >= Duration::from_millis(1500), "{took:?}");
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
        // The next time b is taken as soon as it answers.
        let (r, log, took) = remembering(&yaml, "abc", &a_down_b_up(), &home);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(
            log,
            [
                "abc: b was used last on these networks",
                "abc: b answers ping, using b",
                "abc: a not waited for: b was used last on these networks",
                "abc: c not waited for: b was used last on these networks",
            ]
        );
        assert!(took < Duration::from_millis(1000), "{took:?}");
        // The confirmation finds a still down, so b stays.
        std::thread::sleep(Duration::from_millis(1600));
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
        // `user@abc` is the same alias, and logs in as the user given.
        let (r, _, _) = remembering(&yaml, "you@abc", &a_down_b_up(), &home);
        assert_eq!(r, Ok("you@b".into()));
    }

    #[test]
    fn the_first_in_rank_is_not_remembered_and_forgets_what_was() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        let (r, _, _) = remembering(ABC, "abc", &Fake::up(&["b"]), &home);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
        // b is down now and a, first in rank, answers: the usual walk,
        // and nothing left to remember.
        let (r, log, _) = remembering(ABC, "abc", &Fake::up(&["a"]), &home);
        assert_eq!(r, Ok("a".into()));
        assert_eq!(log[0], "abc: b was used last on these networks");
        assert_eq!(log[1], "abc: a answers ping, using a");
        assert_eq!(home.recall("abc"), None);
    }

    #[test]
    fn an_entry_used_last_that_is_down_costs_nothing_beyond_the_deadline() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        home.remember("abc", Some("c")).unwrap();
        // c does not answer at all now; a down, b up: the usual walk, and
        // in one deadline, not two.
        let fake = Fake::new(&[("a", 5000, true), ("b", 0, true), ("c", 5000, true)]);
        let (r, log, took) = remembering(&abc_within("1s"), "abc", &fake, &home);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(
            log,
            [
                "abc: c was used last on these networks",
                "abc: a does not answer ping within 1s",
                "abc: b answers ping, using b",
                "abc: c not tried: b was chosen first",
            ]
        );
        assert!(took < Duration::from_millis(1900), "{took:?}");
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
        // Nothing answering at all: the error is the usual one, and the
        // memory stands, nothing having answered in its place.
        let (r, _, _) = remembering(&abc_within("100ms"), "abc", &Fake::new(&[]), &home);
        assert_eq!(
            r,
            Err("no host for 'abc' is reachable (tried a, b, c)".into())
        );
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
    }

    #[test]
    fn a_higher_ranked_host_back_up_is_the_one_the_next_connection_takes() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        home.remember("abc", Some("b")).unwrap();
        // a is back, if slower to answer than b: this connection takes b,
        // the one remembered, and the confirmation sees a answer.
        let fake = Fake::new(&[("a", 200, true), ("b", 0, true)]);
        let (r, log, _) = remembering(&abc_within("2s"), "abc", &fake, &home);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(log[1], "abc: b answers ping, using b");
        // a is first in rank, so the memory is forgotten: the next
        // connection waits for a again, as without it.
        wait_recall(&home, "abc", None);
        let (r, log, _) = remembering(&abc_within("2s"), "abc", &fake, &home);
        assert_eq!(r, Ok("a".into()));
        assert_eq!(log[0], "abc: a answers ping, using a");
        // And with b remembered but c listed... a second fallback: a down,
        // b back, c remembered -- the confirmation remembers b.
        home.remember("abc", Some("c")).unwrap();
        let fake = Fake::new(&[("a", 0, false), ("b", 200, true), ("c", 0, true)]);
        let (r, _, _) = remembering(&abc_within("2s"), "abc", &fake, &home);
        assert_eq!(r, Ok("c".into()));
        wait_recall(&home, "abc", Some("b"));
    }

    #[test]
    fn a_memory_is_for_the_networks_it_was_made_on() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        home.remember("abc", Some("b")).unwrap();
        // At the office b is not what was used last: a is waited for.
        let office = memory_at(&dir, &["10.1.0.5/16"]);
        let (r, log, took) = remembering(&abc_within("300ms"), "abc", &a_down_b_up(), &office);
        assert_eq!(r, Ok("b".into()));
        assert_eq!(log[0], "abc: a does not answer ping within 300ms");
        assert!(took >= Duration::from_millis(300), "{took:?}");
        // Remembered there too now, and home's memory is its own.
        assert_eq!(office.recall("abc").as_deref(), Some("b"));
        home.remember("abc", Some("c")).unwrap();
        assert_eq!(office.recall("abc").as_deref(), Some("b"));
    }

    #[test]
    fn a_memory_the_configuration_no_longer_allows_is_ignored() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        // An entry since removed from the alias: the usual walk, and the
        // choice made replaces it.
        home.remember("abc", Some("gone")).unwrap();
        let (r, log, _) = remembering(&abc_within("200ms"), "abc", &a_down_b_up(), &home);
        assert_eq!(r, Ok("b".into()));
        assert!(!log.iter().any(|l| l.contains("used last")), "{log:?}");
        assert_eq!(home.recall("abc").as_deref(), Some("b"));
        // An entry ranked behind an unchecked one cannot be chosen, so it
        // is not taken through the memory either.
        let lab = "aliases:\n  lab:\n    - host: lab1\n    - host: lab2\n      \
                   reachability_check: false\n    - host: lab3\n";
        home.remember("lab", Some("lab3")).unwrap();
        let (r, log, _) = remembering(lab, "lab", &Fake::up(&["lab3"]), &home);
        assert_eq!(r, Ok("lab2".into()));
        assert!(!log.iter().any(|l| l.contains("used last")), "{log:?}");
    }

    #[test]
    fn an_unchecked_entry_used_last_is_taken_at_once() {
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        let lab = "reachability_timeout: 2s\naliases:\n  lab:\n    - host: lab1\n    \
                   - host: lab2\n      reachability_check: false\n";
        let fake = Fake::new(&[("lab1", 5000, true)]);
        home.remember("lab", Some("lab2")).unwrap();
        let (r, log, took) = remembering(lab, "lab", &fake, &home);
        assert_eq!(r, Ok("lab2".into()));
        assert!(
            log[1].starts_with("lab: using lab2 (reachability_check is off, "),
            "{log:?}"
        );
        assert_eq!(
            log[2],
            "lab: lab1 not waited for: lab2 was used last on these networks"
        );
        assert!(took < Duration::from_millis(1000), "{took:?}");
    }

    #[test]
    fn a_memory_that_cannot_be_written_only_says_so() {
        if crate::sys::getuid() == 0 {
            return; // root writes through any mode
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        let state = home.path().parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        let (r, log, _) = remembering(ABC, "abc", &Fake::up(&["b"]), &home);
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(r, Ok("b".into()));
        let last = log.last().unwrap();
        assert!(
            last.starts_with(&format!(
                "abc: cannot remember the choice in {}: ",
                home.path().display()
            )),
            "{log:?}"
        );
        assert_eq!(home.recall("abc"), None);
    }

    #[test]
    fn with_prefer_local_network_a_memory_behind_an_unchecked_entry_is_ignored() {
        // lab3 was used last, but lab2 is unchecked and ahead of it: the walk
        // takes lab2 outright whatever the resolver says, so the memory must
        // not send the connection to lab3 (the bug: it did, with the rank
        // unknown under prefer_local_network).
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        home.remember("lab", Some("lab3")).unwrap();
        let yaml = "aliases:\n  lab:\n    prefer_local_network: true\n    hosts:\n      \
                    - host: lab1\n      - host: lab2\n        reachability_check: false\n      \
                    - host: lab3\n";
        let c = config(yaml);
        let fake = Fake::up(&["lab3"]);
        let mut log = Vec::new();
        let r = resolve_remembering(
            "lab",
            &c,
            fake.reachable(),
            &|| on(&["192.168.1.5/24"], HOME_NAMES, 0),
            Some(&home),
            &[crate::ssh::program()],
            None,
            &mut |m| log.push(m),
        );
        assert_eq!(r.unwrap().unwrap().destination(), "lab2");
        assert!(!log.iter().any(|l| l.contains("used last")), "{log:?}");
    }

    #[test]
    fn with_prefer_local_network_the_entry_used_last_does_not_wait_for_the_resolver() {
        // devbox.lan would rank first at home, but its name takes longer
        // than the deadline to resolve and it is down; the memory says
        // devbox.example.com, which answers.
        let dir = TempDir::new();
        let home = memory_at(&dir, HOME);
        home.remember("devbox", Some("devbox.example.com")).unwrap();
        let yaml = home_yaml_within("1s");
        let fake = Fake::new(&[("devbox.example.com", 0, true)]);
        let c = config(&yaml);
        let start = Instant::now();
        let mut log = Vec::new();
        let r = resolve_remembering(
            "devbox",
            &c,
            fake.reachable(),
            &|| on(&["192.168.1.5/24"], HOME_NAMES, 5000),
            Some(&home),
            &[crate::ssh::program()],
            None,
            &mut |m| log.push(m),
        );
        assert_eq!(r.unwrap().unwrap().destination(), "devbox.example.com");
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(
            log[2],
            "devbox: devbox.lan not waited for: devbox.example.com was used last on these networks"
        );
    }

    fn home_yaml_within(deadline: &str) -> String {
        home(&format!(
            "    prefer_local_network: true\n    reachability_timeout: {deadline}\n"
        ))
    }

    // ---- prefer_local_network, host-side (acs-sia) -------------------------

    /// devbox.example.com first, devbox.lan second, as a home alias lists
    /// them; `extra` goes into the alias's settings.
    fn home(extra: &str) -> String {
        format!(
            "aliases:\n  devbox:\n{extra}    hosts:\n      - host: devbox.example.com\n      - host: devbox.lan\n"
        )
    }

    /// This machine on `local` (`addr/prefix`), and a resolver answering
    /// `names` after `delay_ms`.
    fn on(local: &[&str], names: &[(&str, &str)], delay_ms: u64) -> Network {
        let local = local
            .iter()
            .map(|s| {
                let (a, p) = s.split_once('/').unwrap();
                LocalNet::new(a.parse().unwrap(), p.parse().unwrap())
            })
            .collect();
        let names: Vec<(String, std::net::IpAddr)> = names
            .iter()
            .map(|(n, a)| (n.to_string(), a.parse().unwrap()))
            .collect();
        Network {
            local,
            resolve: Arc::new(move |host: &str, _| {
                std::thread::sleep(Duration::from_millis(delay_ms));
                names
                    .iter()
                    .filter(|(n, _)| n == host)
                    .map(|(_, a)| *a)
                    .collect()
            }),
        }
    }

    /// Resolve `devbox` in `yaml` with every host answering as `fake` says
    /// and `network` as this machine's; the destination and the log.
    fn located(
        yaml: &str,
        fake: &Arc<Fake>,
        network: Network,
    ) -> (Result<String, String>, Vec<String>) {
        let c = config(yaml);
        let mut log = Vec::new();
        let network = std::sync::Mutex::new(Some(network));
        let r = resolve(
            "devbox",
            &c,
            fake.reachable(),
            &|| network.lock().unwrap().take().expect("asked twice"),
            &mut |m| log.push(m),
        );
        (r.map(|e| e.unwrap().destination()), log)
    }

    const HOME_NAMES: &[(&str, &str)] = &[
        ("devbox.lan", "192.168.1.20"),
        ("devbox.lan", "fd00:1::20"),
        ("devbox.example.com", "203.0.113.9"),
    ];

    #[test]
    fn a_host_on_a_local_network_goes_first_in_either_family() {
        let yaml = home("    prefer_local_network: true\n");
        let both = || Fake::up(&["devbox.example.com", "devbox.lan"]);
        // IPv4: at home on 192.168.1.0/24, devbox.lan (listed second) it is.
        let (r, log) = located(&yaml, &both(), on(&["192.168.1.5/24"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.lan".into()));
        assert_eq!(
            log,
            [
                "devbox: devbox.lan is on the local network 192.168.1.0/24",
                "devbox: devbox.lan answers ping, using devbox.lan (on 192.168.1.0/24)",
                "devbox: devbox.example.com not tried: devbox.lan was chosen first",
            ]
        );
        // IPv6 alone matches too.
        let (r, log) = located(&yaml, &both(), on(&["fd00:1::5/64"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.lan".into()));
        assert!(log[1].ends_with("(on fd00:1::/64)"), "{log:?}");
        // Elsewhere, on no network of theirs: the configured order.
        let (r, _) = located(&yaml, &both(), on(&["10.0.0.5/24"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.example.com".into()));
    }

    #[test]
    fn a_local_host_must_still_answer_and_beats_a_preferred_one() {
        let yaml = home("    prefer_local_network: true\n");
        // On the network but not answering: the next in rank.
        let fake = Fake::up(&["devbox.example.com"]);
        let (r, log) = located(&yaml, &fake, on(&["192.168.1.5/24"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert_eq!(
            log[1],
            "devbox: devbox.lan does not answer ping within 500ms"
        );
        // prefer: true on the other host: the local network still wins.
        let yaml = "aliases:\n  devbox:\n    prefer_local_network: true\n    hosts:\n      - host: devbox.example.com\n        prefer: true\n      - host: devbox.lan\n";
        let fake = Fake::up(&["devbox.example.com", "devbox.lan"]);
        let (r, _) = located(yaml, &fake, on(&["192.168.1.5/24"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.lan".into()));
    }

    #[test]
    fn without_the_setting_or_with_a_slow_resolver_the_order_decides() {
        let fake = Fake::up(&["devbox.example.com", "devbox.lan"]);
        // Off: the network is never asked for (it would panic).
        let c = config(&home(""));
        let r = resolve(
            "devbox",
            &c,
            fake.reachable(),
            &|| panic!("the network was asked for"),
            &mut |_| {},
        );
        assert_eq!(r.unwrap().unwrap().destination(), "devbox.example.com");
        // On, but the names resolve only after the 100ms deadline: no match,
        // and the choice still takes one deadline, not more.
        let yaml = home("    prefer_local_network: true\n    reachability_timeout: 100ms\n");
        let start = Instant::now();
        let (r, _) = located(&yaml, &fake, on(&["192.168.1.5/24"], HOME_NAMES, 1000));
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert!(
            start.elapsed() < Duration::from_millis(800),
            "{:?}",
            start.elapsed()
        );
    }

    // ---- local_networks, caller-side (acs-9yv) -----------------------------

    /// The bead's example: the target at 172.16.8.2, this machine on
    /// 172.16.1.65 -- the same site, a different /24 -- and an IPv6 pair
    /// beside it, likewise a /64 apart.
    const SITE_NAMES: &[(&str, &str)] = &[
        ("devbox.lan", "172.16.8.2"),
        ("devbox.lan", "2001:db8:1:8::2"),
        ("devbox.example.com", "203.0.113.9"),
    ];

    /// This machine at the site, on its own /24 and /64.
    fn at_site() -> Network {
        on(&["172.16.1.65/24", "2001:db8:1:1::65/64"], SITE_NAMES, 0)
    }

    fn both_up() -> Arc<Fake> {
        Fake::up(&["devbox.example.com", "devbox.lan"])
    }

    /// devbox.example.com first, then devbox.lan carrying `nets` as its
    /// own `local_networks`.
    fn lan_on(nets: &str) -> String {
        format!(
            "aliases:\n  devbox:\n    hosts:\n      - host: devbox.example.com\n      \
             - host: devbox.lan\n        local_networks: {nets}\n"
        )
    }

    #[test]
    fn an_entry_is_local_when_this_machine_is_on_one_of_its_networks() {
        // The interfaces' own prefixes are too narrow to reach the target,
        // and nothing else says the site is local: configured order.
        let (r, log) = located(&lan_on("[10.0.0.0/8]"), &both_up(), at_site());
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert!(
            !log.iter().any(|l| l.contains("this machine is on")),
            "{log:?}"
        );
        // This machine at 172.16.1.65 is inside the entry's /16, so the
        // entry is the local one although it is listed second.
        let (r, log) = located(&lan_on("[172.16.0.0/16]"), &both_up(), at_site());
        assert_eq!(r, Ok("devbox.lan".into()));
        assert_eq!(
            log,
            [
                "devbox: this machine is on 172.16.0.0/16, so devbox.lan is local",
                "devbox: devbox.lan answers ping, using devbox.lan (this machine is on 172.16.0.0/16)",
                "devbox: devbox.example.com not tried: devbox.lan was chosen first",
            ]
        );
        // IPv6 the same way, matched against this machine's 2001:db8:1:1::65.
        let (r, log) = located(&lan_on("[2001:db8:1::/48]"), &both_up(), at_site());
        assert_eq!(r, Ok("devbox.lan".into()));
        assert_eq!(
            log[0],
            "devbox: this machine is on 2001:db8:1::/48, so devbox.lan is local"
        );
        // The first of the entry's own networks this machine is on is the
        // one named.
        let (r, log) = located(
            &lan_on("[10.0.0.0/8, 172.16.0.0/16, 2001:db8:1::/48]"),
            &both_up(),
            at_site(),
        );
        assert_eq!(r, Ok("devbox.lan".into()));
        assert_eq!(
            log[0],
            "devbox: this machine is on 172.16.0.0/16, so devbox.lan is local"
        );
    }

    /// The regression test for acs-9yv: the address tested is the
    /// **caller's**, not the host's. As acs-c9d built it, a host inside the
    /// configured network was ranked first wherever the caller was; here
    /// the host is inside it and the caller is not, so it is not.
    #[test]
    fn a_host_inside_the_network_is_not_local_when_the_caller_is_elsewhere() {
        let yaml = lan_on("[172.16.0.0/16]");
        // devbox.lan resolves to 172.16.8.2, inside the entry's /16 --
        // which is exactly what the old, target-side test matched on. From
        // a coffee shop on 10.0.0.0/8 it must not rank first.
        let (r, log) = located(&yaml, &both_up(), on(&["10.0.0.5/8"], SITE_NAMES, 0));
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert!(!log.iter().any(|l| l.contains("local")), "{log:?}");
        // Nor when the machine has no usable network at all.
        let (r, log) = located(&yaml, &both_up(), on(&[], SITE_NAMES, 0));
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert!(!log.iter().any(|l| l.contains("local")), "{log:?}");
        // Back at the site, the same configuration ranks it first.
        let (r, _) = located(&yaml, &both_up(), at_site());
        assert_eq!(r, Ok("devbox.lan".into()));
    }

    #[test]
    fn a_caller_side_match_needs_no_resolver_and_no_prefer_local_network() {
        // No `prefer_local_network`, and a resolver that would hang past
        // the deadline: the caller-side rank is known without it, so the
        // choice is immediate and right.
        let yaml = lan_on("[172.16.0.0/16]");
        let start = Instant::now();
        let (r, _) = located(
            &yaml,
            &both_up(),
            on(&["172.16.1.65/24"], SITE_NAMES, 10_000),
        );
        assert_eq!(r, Ok("devbox.lan".into()));
        assert!(
            start.elapsed() < Duration::from_millis(400),
            "{:?}",
            start.elapsed()
        );
        // With no entry carrying the setting and `prefer_local_network`
        // off, the network is never asked for at all.
        let c = config(&home(""));
        let r = resolve(
            "devbox",
            &c,
            both_up().reachable(),
            &|| panic!("the network was asked for"),
            &mut |_| {},
        );
        assert_eq!(r.unwrap().unwrap().destination(), "devbox.example.com");
    }

    #[test]
    fn a_local_entry_must_still_answer_and_beats_a_preferred_one() {
        // Local but not answering: the next in rank.
        let fake = Fake::up(&["devbox.example.com"]);
        let (r, log) = located(&lan_on("[172.16.0.0/16]"), &fake, at_site());
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert_eq!(
            log[1],
            "devbox: devbox.lan does not answer ping within 500ms"
        );
        // prefer: true on the other host: the local entry still wins.
        let yaml = "aliases:\n  devbox:\n    hosts:\n      - host: devbox.example.com\n        \
                    prefer: true\n      - host: devbox.lan\n        \
                    local_networks: [172.16.0.0/16]\n";
        let (r, _) = located(yaml, &both_up(), at_site());
        assert_eq!(r, Ok("devbox.lan".into()));
    }

    #[test]
    fn the_two_directions_sit_side_by_side_and_the_host_side_is_named_first() {
        // devbox.lan is local to the caller by its own setting;
        // devbox.example.com is on one of this machine's interfaces'
        // networks. Both are local, so configured order decides between
        // them -- and each is named the way it matched.
        let yaml = "aliases:\n  devbox:\n    prefer_local_network: true\n    hosts:\n      \
                    - host: devbox.example.com\n      - host: devbox.lan\n        \
                    local_networks: [172.16.0.0/16]\n";
        let names = &[
            ("devbox.lan", "172.16.8.2"),
            ("devbox.example.com", "192.168.1.9"),
        ];
        let (r, log) = located(
            yaml,
            &both_up(),
            on(&["192.168.1.5/24", "172.16.1.65/24"], names, 0),
        );
        assert_eq!(r, Ok("devbox.example.com".into()));
        assert_eq!(
            log[..2],
            [
                "devbox: devbox.example.com is on the local network 192.168.1.0/24",
                "devbox: this machine is on 172.16.0.0/16, so devbox.lan is local",
            ]
        );
        // Where one entry matches both ways, the host's own network is the
        // statement named: devbox.lan resolves onto this machine's /24 and
        // its own setting also holds.
        let yaml = "aliases:\n  devbox:\n    prefer_local_network: true\n    hosts:\n      \
                    - host: devbox.example.com\n      - host: devbox.lan\n        \
                    local_networks: [192.168.0.0/16]\n";
        let (r, log) = located(yaml, &both_up(), on(&["192.168.1.5/24"], HOME_NAMES, 0));
        assert_eq!(r, Ok("devbox.lan".into()));
        assert_eq!(
            log[0],
            "devbox: devbox.lan is on the local network 192.168.1.0/24"
        );
    }

    #[test]
    fn the_rank_is_local_network_then_prefer_then_order() {
        let c = config(
            "aliases:\n  x:\n    - host: a\n    - host: b\n      prefer: true\n    - host: c\n    - host: d\n",
        );
        let entries = &c.alias("x").unwrap().entries;
        let n = LocalNet::new("192.168.1.5".parse().unwrap(), 24);
        let (host, caller) = (Some(Local::Host(n)), Some(Local::Caller(n)));
        assert_eq!(rank(entries, &[]), [1, 0, 2, 3]);
        assert_eq!(rank(entries, &[None, None, None, host]), [3, 1, 0, 2]);
        assert_eq!(rank(entries, &[None, host, host, None]), [1, 2, 0, 3]);
        // Either direction makes an entry local, and the two rank alike:
        // among the local ones, configured order decides (acs-9yv).
        assert_eq!(rank(entries, &[None, None, None, caller]), [3, 1, 0, 2]);
        assert_eq!(rank(entries, &[caller, None, host, None]), [0, 2, 1, 3]);
    }

    #[test]
    fn the_aliass_own_deadline_is_the_one_used() {
        let yaml = "\
reachability_timeout: 2s
aliases:
  quick:
    reachability_timeout: 250ms
    hosts: [{host: a}]
  plain: [{host: b}]
";
        let fake = Fake::up(&["a", "b"]);
        assert_eq!(timed(yaml, "quick", &fake).0, Ok("a".into()));
        assert_eq!(timed(yaml, "plain", &fake).0, Ok("b".into()));
        fake.pinged();
        let asked = fake.asked.lock().unwrap().clone();
        assert_eq!(
            asked,
            [
                ("a".to_string(), Duration::from_millis(250)),
                ("b".to_string(), Duration::from_secs(2))
            ]
        );
    }

    /// An executable `sh` script in `dir`.
    fn script(dir: &TempDir, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// The backstop is the deadline's whole seconds plus two, and the exit
    /// code is the ping's own.
    ///
    /// **The deadlines are generous on purpose** (acs-ryz). They are not
    /// what is being asserted — the argv is, and the code — but each one
    /// has to cover a `fork`, an `exec` and a shell's startup, and this
    /// binary runs three hundred tests twelve at a time, many of which
    /// spawn processes of their own. At a second and a half, `exit 1`
    /// missed it: `cargo test --lib` failed here four runs out of four on
    /// a laptop at load average six. A ping that is going to answer
    /// answers in milliseconds, so nothing waits these out; what they buy
    /// is that a busy host cannot turn "the deadline was applied" into
    /// "the host is down". `ping_is_killed_at_the_deadline` below is the
    /// test that the deadline *is* enforced, and it keeps a short one.
    #[test]
    fn ping_is_one_packet_with_a_backstop_past_the_deadline() {
        let dir = TempDir::new();
        let args = dir.path().join("args");
        let p = script(&dir, "ping", &format!("echo \"$@\" > '{}'", args.display()));
        let flag = if cfg!(target_os = "macos") {
            "-t"
        } else {
            "-W"
        };
        // Fractional, so the backstop is seen to truncate and add two.
        for (ms, secs) in [(5500, 7), (6500, 8), (9000, 11)] {
            assert_eq!(
                ping_with(p.as_os_str(), "h.lan", Duration::from_millis(ms)),
                Some(0)
            );
            assert_eq!(
                std::fs::read_to_string(&args).unwrap(),
                format!("-c 1 {flag} {secs} -- h.lan\n")
            );
        }
        let down = script(&dir, "down", "exit 1");
        assert_eq!(
            ping_with(down.as_os_str(), "h", Duration::from_secs(10)),
            Some(1)
        );
        let none = dir.path().join("no-such-ping");
        assert_eq!(
            ping_with(none.as_os_str(), "h", Duration::from_secs(10)),
            None
        );
    }

    /// The deadline ends the ping, and the ping is killed rather than left
    /// running to answer into nothing.
    ///
    /// **Neither half now reads a clock it can lose** (acs-2dc).
    ///
    /// The first is an upper bound, which is the one direction load
    /// breaks, so the two things it tells apart are put absurdly far
    /// apart instead of tightly: half a minute of ping against a tenth of
    /// a second of deadline, and ten seconds to say which happened — a
    /// hundred deadlines, and still a third of the ping. It used to be 800
    /// ms against a ping of one second, which is 700 ms of slack for a
    /// `fork`, an `exec` and a shell's startup on a host running three
    /// hundred tests twelve at a time (acs-cu8's move, the same shape as
    /// `ping_is_one_packet_with_a_backstop_past_the_deadline` above).
    ///
    /// The second used to sleep a fixed 1.3 s and then look for a `touch`
    /// that must not have happened. Now it waits for a shell of its own,
    /// started *after* the kill and sleeping as long as the ping would
    /// have, to finish: if the host is starved, both are starved, which is
    /// what a wall-clock sleep cannot say (acs-o6x).
    #[test]
    fn ping_is_killed_at_the_deadline() {
        let dir = TempDir::new();
        let never = script(&dir, "never", "sleep 30");
        let start = Instant::now();
        assert_eq!(
            ping_with(never.as_os_str(), "h", Duration::from_millis(100)),
            None
        );
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );

        let late = dir.path().join("late");
        let p = script(
            &dir,
            "ping",
            &format!("sleep 2; touch '{}'", late.display()),
        );
        assert_eq!(
            ping_with(p.as_os_str(), "h", Duration::from_millis(100)),
            None
        );
        let same = Command::new("/bin/sh")
            .args(["-c", "sleep 2"])
            .status()
            .unwrap();
        assert!(same.success());
        // Killed, not left to answer late: a shell that started later has
        // already finished the wait this one was cut off in.
        assert!(!late.exists());
    }

    // ---- reachability_tcp: the ssh port instead of a ping (acs-fbes) -------

    /// A ping that has exited is answered then, not at the deadline: the
    /// stdout capture `ssh -G` needs must not make a ping without one wait
    /// for output that never comes. Half the deadline is far more than an
    /// `exit 0` takes, and far less than the whole.
    #[test]
    fn a_ping_that_has_exited_is_not_waited_out() {
        let dir = TempDir::new();
        let p = script(&dir, "ping", "exit 0");
        let start = Instant::now();
        assert_eq!(
            ping_with(p.as_os_str(), "h", Duration::from_secs(60)),
            Some(0)
        );
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{:?}",
            start.elapsed()
        );
    }

    /// A listener that is up and a port that is closed, both on 127.0.0.1.
    fn ports() -> (std::net::TcpListener, u16) {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        drop(closed);
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        (open, closed_port)
    }

    /// A fake `ssh` whose `-G` answers for `a` (the closed port), `me@b`
    /// (the open one), `j` (through a ProxyJump) and `slow` (never in
    /// time); anything else fails, as ssh does for a bad destination.
    fn fake_ssh(dir: &TempDir, open: u16, closed: u16) -> OsString {
        let body = format!(
            "[ \"$1\" = -G ] || exit 2\nfor d; do :; done\ncase \"$d\" in\n\
             a) printf 'hostname 127.0.0.1\\nport {closed}\\n' ;;\n\
             me@b) printf 'hostname 127.0.0.1\\nport {open}\\nproxycommand none\\n' ;;\n\
             j) printf 'hostname j.internal\\nport 22\\nproxyjump bastion\\n' ;;\n\
             slow) sleep 30 ;;\n\
             *) exit 255 ;;\n\
             esac"
        );
        script(dir, "ssh", &body).into_os_string()
    }

    /// Resolve `name` in `yaml` with `ssh` as the program `ssh -G` runs.
    fn probing(
        yaml: &str,
        name: &str,
        fake: &Arc<Fake>,
        ssh: &OsString,
        memory: Option<&Memory>,
    ) -> (Result<String, String>, Vec<String>, Duration) {
        let c = config(yaml);
        let mut log = Vec::new();
        let start = Instant::now();
        let r = resolve_remembering(
            name,
            &c,
            fake.reachable(),
            &no_network,
            memory,
            std::slice::from_ref(ssh),
            None,
            &mut |m| log.push(m),
        );
        (r.map(|e| e.unwrap().destination()), log, start.elapsed())
    }

    const TCP: &str = "\
reachability_timeout: 5s
aliases:
  ab:
    reachability_tcp: true
    hosts:
      - host: a
      - host: b
        user: me
";

    #[test]
    fn a_host_is_checked_by_connecting_to_the_port_ssh_dials() {
        let dir = TempDir::new();
        let (open, closed) = ports();
        let ssh = fake_ssh(&dir, open.local_addr().unwrap().port(), closed);
        // Both would answer a ping: the ports decide, and nothing is pinged.
        let fake = Fake::up(&["a", "b"]);
        let (r, log, _) = probing(TCP, "ab", &fake, &ssh, None);
        assert_eq!(r, Ok("me@b".into()));
        let port = open.local_addr().unwrap().port();
        assert_eq!(
            log,
            [
                format!("ab: a does not answer on port {closed} within 5s"),
                format!("ab: b answers on port {port}, using me@b"),
            ]
        );
        assert!(fake.pinged().is_empty(), "{:?}", fake.pinged());
        // The connection was really made, to the listener.
        open.set_nonblocking(true).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while open.accept().is_err() {
            assert!(Instant::now() < end, "no connection reached the listener");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Without the setting the same alias is pinged as before.
        let plain = TCP.replace("    reachability_tcp: true\n", "");
        let (r, log, _) = probing(&plain, "ab", &fake, &ssh, None);
        assert_eq!(r, Ok("a".into()));
        assert_eq!(log[0], "ab: a answers ping, using a");
    }

    /// KNOCK_DESIGN §6.1: an entry with a knock and `reachability_tcp` is
    /// knocked before its probe, since without the knock the probe could
    /// never connect; the dial after it reuses that knock (§3.4).
    #[test]
    fn a_tcp_probe_knocks_first() {
        let dir = TempDir::new();
        let (open, closed) = ports();
        let port = open.local_addr().unwrap().port();
        let ssh = fake_ssh(&dir, port, closed);
        let knockd = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let k = knockd.local_addr().unwrap().port();
        let yaml = format!(
            "reachability_timeout: 5s\naliases:\n  b:\n    reachability_tcp: true\n    \
             hosts:\n      - host: b\n        user: me\n        knock: {k}:udp,{k}:udp\n"
        );
        let fake = Fake::up(&["b"]);
        let (r, log, _) = probing(&yaml, "b", &fake, &ssh, None);
        assert_eq!(r, Ok("me@b".into()));
        assert_eq!(
            log,
            [format!(
                "b: b answers on port {port}, knocked first (2 knocks), using me@b"
            )]
        );
        knockd
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        for _ in 0..2 {
            assert_eq!(knockd.recv(&mut [0u8; 8]).unwrap(), 0, "an empty datagram");
        }
        // The dial that follows is within 2 s of it, and is not knocked
        // again.
        let seq = Knock::parse(&format!("{k}:udp,{k}:udp")).unwrap();
        let lo = "127.0.0.1".parse().unwrap();
        let again = crate::knock::send(&[lo], &seq, &Default::default()).unwrap();
        assert_eq!((again.knocked, again.reused), (vec![], vec![lo]));
    }

    #[test]
    fn a_host_behind_a_proxy_is_pinged_instead() {
        let dir = TempDir::new();
        let (open, closed) = ports();
        let ssh = fake_ssh(&dir, open.local_addr().unwrap().port(), closed);
        // The deadline is generous for the reason the ping tests give
        // (acs-ryz): it covers the fake `ssh -G`'s fork, exec and shell
        // startup, which on a loaded host outran the default 500ms and
        // left the host unanswered (acs-22hd).
        let yaml = "reachability_timeout: 5s\nreachability_tcp: true\naliases:\n  j: [{host: j}]\n";
        let fake = Fake::up(&["j"]);
        let (r, log, _) = probing(yaml, "j", &fake, &ssh, None);
        assert_eq!(r, Ok("j".into()));
        assert_eq!(
            log,
            ["j: j answers ping (ssh reaches it through a proxy), using j"]
        );
        // The entry's own host is what is pinged, as without the setting.
        assert_eq!(fake.pinged(), ["j"]);
    }

    /// `ssh -G` is held to the deadline like a ping: one that does not
    /// answer in time is killed, and the host counts as not answering.
    #[test]
    fn ssh_g_shares_the_deadline() {
        let dir = TempDir::new();
        let (open, closed) = ports();
        let ssh = fake_ssh(&dir, open.local_addr().unwrap().port(), closed);
        let yaml = "\
reachability_timeout: 100ms
aliases:
  s:
    reachability_tcp: true
    hosts: [{host: slow}, {host: nowhere}]
";
        let (r, log, took) = probing(yaml, "s", &Fake::new(&[]), &ssh, None);
        assert_eq!(
            r,
            Err("no host for 's' is reachable (tried slow, nowhere)".into())
        );
        // Whether the killed `ssh -G` said so before the deadline or just
        // after it, the line is the same up to the parenthesis.
        assert_eq!(log.len(), 2, "{log:?}");
        for (line, host) in log.iter().zip(["slow", "nowhere"]) {
            let want = format!("s: {host} does not answer on its ssh port");
            assert!(line.starts_with(&want), "{log:?}");
            assert!(line.ends_with(" within 100ms"), "{log:?}");
        }
        assert!(took < Duration::from_secs(10), "{took:?}");
    }

    /// The entry used last here (acs-zpj) is checked on its port too, and
    /// taken as soon as it connects.
    #[test]
    fn the_entry_used_last_is_taken_once_its_port_answers() {
        let dir = TempDir::new();
        let (open, closed) = ports();
        let port = open.local_addr().unwrap().port();
        let ssh = fake_ssh(&dir, port, closed);
        let home = memory_at(&dir, HOME);
        let fake = Fake::new(&[]);
        let (r, _, _) = probing(TCP, "ab", &fake, &ssh, Some(&home));
        assert_eq!(r, Ok("me@b".into()));
        assert_eq!(home.recall("ab").as_deref(), Some("b"));
        let (r, log, _) = probing(TCP, "ab", &fake, &ssh, Some(&home));
        assert_eq!(r, Ok("me@b".into()));
        assert_eq!(
            log,
            [
                "ab: b was used last on these networks".to_string(),
                format!("ab: b answers on port {port}, using me@b"),
                "ab: a not waited for: b was used last on these networks".into(),
            ]
        );
        assert!(fake.pinged().is_empty(), "{:?}", fake.pinged());
    }

    /// acs-s9hl: the alias of the bead, with goratschin's internal name
    /// and its LAN name, and a chain behind fellmer.
    const TUNNEL: &str = "\
aliases:
  fellmer:
    tunnel_via: goratschin
    hosts:
      - host: fellmer.local
      - host: fellmer.backup
  goratschin:
    user: gate
    hosts:
      - host: goratschin.internal
      - host: goratschin.lan
  deep:
    tunnel_via: fellmer
    user: root
    hosts:
      - host: deep.local
";

    fn tunnel(name: &str, fake: &Arc<Fake>) -> (Result<HostEntry, String>, Vec<String>) {
        let c = config(TUNNEL);
        let mut log = Vec::new();
        let r = resolve(name, &c, fake.reachable(), &no_network, &mut |m| {
            log.push(m)
        });
        (r.map(|e| e.unwrap()), log)
    }

    /// The jump alias is resolved as usual, its hosts pinged; the
    /// tunnelled alias's own hosts are not pinged at all, and its first is
    /// taken with the chosen jump host as its `-J`.
    #[test]
    fn tunnel_via_dials_the_first_host_through_the_jump_alias_choice() {
        let fake = Fake::up(&["goratschin.lan"]);
        let (r, log) = tunnel("fellmer", &fake);
        let e = r.unwrap();
        assert_eq!(e.destination(), "fellmer.local");
        assert_eq!(e.jump.as_deref(), Some("gate@goratschin.lan"));
        assert_eq!(fake.pinged(), ["goratschin.internal", "goratschin.lan"]);
        assert!(
            log.iter().any(|l| l.starts_with(
                "fellmer: tunnelling through gate@goratschin.lan (tunnel_via goratschin, "
            )),
            "{log:?}"
        );
        assert!(
            log.iter().any(|l| {
                l.starts_with(
                "fellmer: using fellmer.local (reached through tunnel_via, so not checked from here"
            )
            }),
            "{log:?}"
        );
    }

    /// Every resolve chooses the jump host afresh: once the internal name
    /// answers (another network), the redial goes through it instead.
    #[test]
    fn tunnel_via_chooses_the_jump_host_again_on_every_resolve() {
        let (r, _) = tunnel("fellmer", &Fake::up(&["goratschin.lan"]));
        assert_eq!(r.unwrap().jump.as_deref(), Some("gate@goratschin.lan"));
        let (r, _) = tunnel("fellmer", &Fake::up(&["goratschin.internal"]));
        assert_eq!(r.unwrap().jump.as_deref(), Some("gate@goratschin.internal"));
    }

    /// A login name on the command line is for the destination, never for
    /// the jump host; a chain is every hop in order, as `-J a,b`.
    #[test]
    fn tunnel_via_keeps_the_user_on_the_destination_and_chains_hops() {
        let (r, _) = tunnel("me@fellmer", &Fake::up(&["goratschin.internal"]));
        let e = r.unwrap();
        assert_eq!(e.destination(), "me@fellmer.local");
        assert_eq!(e.jump.as_deref(), Some("gate@goratschin.internal"));
        let (r, _) = tunnel("deep", &Fake::up(&["goratschin.internal"]));
        let e = r.unwrap();
        assert_eq!(e.destination(), "root@deep.local");
        assert_eq!(
            e.jump.as_deref(),
            Some("gate@goratschin.internal,fellmer.local")
        );
    }

    /// No jump host answers: the error names the jump alias's hosts, and
    /// no host is dialled.
    #[test]
    fn tunnel_via_fails_when_no_jump_host_answers() {
        let fake = Fake::up(&[]);
        let (r, _) = tunnel("fellmer", &fake);
        let e = r.unwrap_err();
        assert!(e.contains("no host for 'goratschin' is reachable"), "{e}");
        assert!(e.contains("goratschin.internal, goratschin.lan"), "{e}");
    }

    /// `tunnel`, on a machine whose networks and resolver are `net`'s.
    fn tunnel_from(
        name: &str,
        fake: &Arc<Fake>,
        net: fn() -> Network,
    ) -> (Result<HostEntry, String>, Vec<String>) {
        let c = config(TUNNEL);
        let mut log = Vec::new();
        let r = resolve(name, &c, fake.reachable(), &net, &mut |m| log.push(m));
        (r.map(|e| e.unwrap()), log)
    }

    /// acs-ios4: run on goratschin itself, whose overlay address its
    /// internal name resolves to, `acs fellmer` went `-J` through
    /// goratschin — an ssh back into this machine, which failed. A jump
    /// host that is this machine is dropped, and the alias's hosts are
    /// checked from here as without `tunnel_via`.
    #[test]
    fn tunnel_via_through_this_machine_dials_directly() {
        fn me() -> Network {
            on(
                &["10.80.0.101/32", "192.168.1.45/24"],
                &[("goratschin.internal", "10.80.0.101")],
                0,
            )
        }
        let fake = Fake::up(&["goratschin.internal", "fellmer.local"]);
        let (r, log) = tunnel_from("fellmer", &fake, me);
        let e = r.unwrap();
        assert_eq!(e.destination(), "fellmer.local");
        assert_eq!(e.jump, None);
        assert!(fake.pinged().contains(&"fellmer.local".to_string()));
        assert!(
            log.contains(
                &"fellmer: gate@goratschin.internal is this machine, not tunnelling through goratschin"
                    .to_string()
            ),
            "{log:?}"
        );
        // Behind it, the chain starts at the next hop.
        let (r, _) = tunnel_from("deep", &fake, me);
        assert_eq!(r.unwrap().jump.as_deref(), Some("fellmer.local"));
    }

    /// Loopback is this machine too; an address that is merely on one of
    /// this machine's networks is another machine, still tunnelled through.
    #[test]
    fn tunnel_via_drops_only_a_jump_host_that_is_this_machine() {
        fn lo() -> Network {
            on(&[], &[("goratschin.internal", "127.0.0.1")], 0)
        }
        fn neighbour() -> Network {
            on(
                &["192.168.1.45/24"],
                &[("goratschin.internal", "192.168.1.9")],
                0,
            )
        }
        let up = || Fake::up(&["goratschin.internal", "fellmer.local"]);
        assert_eq!(tunnel_from("fellmer", &up(), lo).0.unwrap().jump, None);
        assert_eq!(
            tunnel_from("fellmer", &up(), neighbour)
                .0
                .unwrap()
                .jump
                .as_deref(),
            Some("gate@goratschin.internal")
        );
    }

    /// An IPv6 literal is bracketed in `-J`, where a bare colon is a port.
    #[test]
    fn a_jump_hop_brackets_an_ipv6_literal() {
        let c = config("aliases:\n  v6:\n    - host: fd00::1\n      user: u\n");
        let e = &c.alias("v6").unwrap().entries[0];
        assert_eq!(jump_hop(e), "u@[fd00::1]");
    }
}
