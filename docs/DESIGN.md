# acs — design

**Status:** Built — acs v1 implemented and verified (see
[VERIFICATION.md](VERIFICATION.md)).

`acs` (*Ad-hoc Connectivity Shell*) replaces the `dsh` shell function (`ssh` +
`dtach`) with **one Rust binary** that is both the local client and the remote
session holder. It keeps the property `dsh` exists for — an **unfiltered** byte
stream between the remote program and the local terminal — and adds what `dsh`
cannot do: lossless resume after a network drop, a local command key, and
self-installation on the remote.

## 1. What exists today

### 1.1 `dsh` (`~/.zshrc`)

```text
dsh <host> [session]        attach or create (session defaults to "main")
dsh <host> [session] -r     redial automatically after a drop
dsh <host> --list           list sessions on <host> and whether attached
```

It runs, per connection:

```sh
ssh -t "$host" "dtach -A /tmp/${sess}.dtach -r winch -z zsh -l"
```

- `-A` attach-or-create, `-r winch` redraw by SIGWINCH on attach, `-z` no
  suspend key; detach key is dtach's default **Ctrl-\\**.
- `-r` wraps that in a loop: `ServerAliveInterval=15`, `ServerAliveCountMax=3`,
  exponential backoff 1 s → 30 s (reset after a connection that lasted 30 s),
  and it **guesses** a clean end from the exit code (`0` or `130`).
- `--list` runs a `sh` script on the host that globs `/tmp/*.dtach` and counts
  `dtach` processes in `ps` output per socket: 0 = stale, 1 = detached,
  2+ = attached.
- Session names are restricted to `[A-Za-z0-9._-]`.

The comment above it states the requirement: *dtach proxies the pty
byte-for-byte, so the local terminal's scrollback keeps working — which is the
whole reason for not using mosh/screen/tmux.*

### 1.2 dtach (0.9, ~1.7 kLOC C)

```mermaid
flowchart LR
    T[local terminal] <-->|pty| S[ssh client]
    S <-->|TCP| D[sshd]
    D <-->|"pty (ssh -t)"| A["dtach -A (attach)"]
    A <-->|unix socket /tmp/sess.dtach| M[dtach master]
    M <-->|pty| Z[zsh -l]
```

- **Master**: `forkpty`s the command, `setsid`, listens on a unix socket, one
  `select` loop. Output is read in 4 KiB chunks and written raw to every
  *attached* client.
- **Client → master** is a fixed 10-byte packet: `type` (PUSH, ATTACH, DETACH,
  WINCH, REDRAW), `len`, and an 8-byte payload (keystrokes or a `winsize`).
  **Master → client** is the raw pty stream with no framing at all.
- **Attach** puts the local tty in raw mode, clears the screen (`ESC[H ESC[J`),
  sends ATTACH, then REDRAW with the window size; the master sets the size and
  `SIGWINCH`es the foreground process group.
- **With no attached client the master still reads the pty and discards the
  output**, so the program never blocks — and everything it printed while you
  were away is gone.
- **Backpressure**: while a client is attached but not writable, the master
  stops reading the pty, so a slow link slows the producer.
- The socket's `S_IXUSR` bit is set while a client is attached (usable as an
  "attached?" probe, which `dsh --list` does not use).

### 1.3 What that combination gets wrong

| Problem | Cause |
| --- | --- |
| Output while the link was down is lost | dtach discards output with no attached client, and bytes in flight in the dead TCP connection are gone |
| Drop detection takes up to 45 s | Relies on ssh `ServerAlive` (15 s × 3) |
| Clean end vs. drop is a guess | Only the ssh exit code (`0`/`130`) is available |
| Two ptys in the path | `ssh -t` allocates a remote pty just to carry dtach's raw stream |
| `TERM` travels only via `ssh -t` | No explicit negotiation of `TERM`/`COLORTERM` |
| Sessions in world-shared `/tmp` | `/tmp/<sess>.dtach` collides between users and leaks names |
| `--list` parses `ps` | No way to ask the master directly |
| Local terminal left in mouse/alt-screen mode after a drop | Nothing resets the modes the remote TUI turned on |
| Reconnect can hang on a dead ssh multiplexer | `~/.ssh/config` has `ControlMaster auto`; a reconnect can try the dead master's socket |
| Remote needs dtach installed | Package-manager dependency on every host |

## 2. Goals and non-goals

### Goals

1. **Unfiltered stream.** Pty output reaches the local terminal byte-for-byte,
   and keystrokes reach the pty byte-for-byte (except the command key, §6).
   No terminal emulation, no screen model, no rewriting — so local scrollback,
   mouse reporting, OSC 52 clipboard, hyperlinks, kitty graphics and keyboard
   protocols, and terminal queries/replies all work as if you had run `ssh -t`.
2. **One binary** for both sides and for both client platforms (macOS and
   Linux), statically linked on Linux, that can install itself on a remote
   (§8). Slim build < 1.21 MB; with the embedded Linux payloads < 2.42 MB.
3. **Survive network interruption** with no lost output, and detect a dead link
   in seconds rather than a minute.
4. **Command mode** on a double-tap of Ctrl-] (§6): `d` detach, `x` exit.
5. Drop-in for `dsh`: same arguments, same session names, same default shell.

### Non-goals

- A multiplexer (no panes, windows, or copy mode — that is tmux).
- Predictive local echo or UDP roaming (mosh). The transport stays ssh.
- Adopting existing dtach sessions — both can run side by side during migration.

## 3. Architecture

One executable, `acs`, with three session roles and two for the copy. Of the
session's, the user only ever types the first; the other two are hidden
subcommands the binary invokes on the remote. The copy is the same split: the
user types `acscp`, and `acs _cp` is its hidden far end.

```mermaid
flowchart LR
    T[local terminal] <-->|"raw tty"| C["acs &lt;host&gt; (client)"]
    C <-->|"framed protocol over ssh -T (no remote pty)"| P["acs _proxy (per connection)"]
    P <-->|"same frames, unix socket"| M["acs _master (per session, daemon)"]
    M <-->|pty| Z["$SHELL -l"]
```

| Role | Runs where | Lifetime | Job |
| --- | --- | --- | --- |
| **client** | local | one terminal session, across reconnects | raw mode, command key, resize, reconnect loop, renders pty bytes to stdout |
| **proxy** | remote, spawned by `sshd` | one ssh connection | find or start the master, then relay frames between ssh's stdio and the master's socket |
| **master** | remote, daemonised | the session | own the pty and child, keep the output ring, serve one active client |
| **copy** (`acscp`, `acs cp`) | local | one copy, across redials | `scp`'s command line; walk and send, or receive and place, files over the copy protocol; resume from the part after a lost link; relay between two hosts ([ACSCP_DESIGN.md](ACSCP_DESIGN.md)) |
| **copy end** (`acs _cp`) | remote, spawned by `sshd` | one ssh connection | the far end of a copy: the same sender or receiver, paths and wildcards from the `HELLO`, its version directory marked used (ACSCP_DESIGN §8) |

The copy is a second program in the same binary, built since acs-hofu
(ACSCP_DESIGN §12): it shares the dial, the install, the ssh master and the
redial with the session, but no session state — `acs _cp` never looks at a
session directory.

Why keep a separate proxy rather than have the master talk to ssh: the master
must outlive every ssh connection, and `sshd` must see its channel close when
the connection ends. The proxy is a dumb relay — ~100 lines — so all state
lives in the master and the client.

**Transport** is `ssh -T -e none -o ServerAliveInterval=0
-o ConnectTimeout=10 <control options> <host> <remote command>`:

- `-T`: no remote pty. The ssh channel is an 8-bit clean pipe carrying frames;
  the only pty is the master's. One pty instead of two.
- `-e none`: ssh's `~.` escape is off (it is already off without a tty; this
  makes it explicit).
- **The control options depend on which call it is** (`Call` in `ssh.rs`).
  The first connection and a side call (`acs list <host>`) reuse an
  ssh master **acs owns** — `ControlMaster=auto` on acs's own
  `ControlPath`, with `ControlPersist` — so a detach-and-reattach, or an
  `acs list <host>` followed by an attach, costs one round trip instead of a
  whole handshake and a second hardware-key touch. A **redial** gets
  `ControlMaster=no -o ControlPath=none` and its own TCP connection, so a
  reconnect never waits on a multiplexer — and where the evidence says the
  master's own connection is the one that just failed, the redial runs
  `ssh -O exit` on it first (§7.1, acs-n1m: not where only the channel on
  it broke, which would drop every other acs session sharing that master).
  `acs list` over every alias (`BatchMode=yes`,
  `ConnectTimeout=10`, §7.3) joins one that is up and never starts one
  (acs-hmv). The whole
  arrangement, its failure modes and how to turn it off are in §7.1 under
  **The ssh master acs owns**, and the decision is §12 decision 10.
- `ServerAliveInterval=0`: liveness is ours (§5.3), much faster than ssh's.
- `ConnectTimeout=10`: a redial into a dead network fails fast and the
  client returns to its backoff wait, where `d` still detaches (§6.1).
  **Not through a proxy** (acs-7sti, §12 decision 18): before every
  session dial `ssh -G`, given the command line's options, says whether
  ssh reaches the host through a `ProxyJump` or `ProxyCommand` — a `-J` or
  `-o ProxyJump=…` on the command line or the user's ssh_config — and if
  so the option is left out. OpenSSH applies it to the banner exchange as
  well as the connect, and behind a proxy the banner waits on the jump
  host's login, so it would cut off a password typed there in more than
  10 s. acs's own dial deadlines bound that dial instead (§5.3). An
  `ssh -G` that fails keeps the option.
- Everything else — keys, agent, `ProxyJump`, host aliases — comes from the
  user's ssh config unchanged, plus any ssh options given on the `acs`
  command line (`-i`, `-p`, `-J`, `-F`, `-o`; §7.1). `acs` has no auth of
  its own, and opens no port of its own: the only local socket it can
  listen on is one `-L` asked ssh for, on the session's connection alone
  (§7.1).

**No ssh-side configuration.** The client runs the system `ssh` binary as a
child process; the `-o` options above are per-invocation overrides and never
touch `~/.ssh/config` or `sshd_config`. The remote needs only what `dsh`
needs today — `sshd` allowing a command, and a POSIX `sh` — plus `gzip` and a
writable `~/.local/share/acs` for self-install (§8). Hosts that pin what ssh
may run (`ForceCommand`, `command=` in `authorized_keys`, restricted shells)
cannot work, as they cannot with `dsh`.

**Noise before the protocol.** Shell startup files sometimes print to stdout
even for non-interactive sessions (an `echo` in `.bashrc`, a `motd` script),
and those bytes would arrive ahead of the first frame. The remote side
therefore writes a marker line, `ACS-READY <proto version>\n`, immediately
before its first frame; the client discards everything before the marker (and
shows it on stderr under `-v`), then switches to frames. `ACS-NEED` (§8) is
found the same way.

**The client does not wait for it to speak first** (acs-trw). The marker says
where the remote's *output* turns into frames; it is not a turn to speak.
Nothing on the remote side reads stdin before the marker is out — the prelude
(§8) never reads it, and the proxy reads its first frame only after printing
the marker — so the client writes its `HELLO` into ssh's stdin the moment ssh
is spawned, and waits for the marker with the greeting already on its way.
Marker and `WELCOME` then come back together instead of a round trip apart,
on the first connection and on every redial (§5.3). Two consequences are
wanted: a `HELLO` left unread when the answer is `ACS-NEED` is discarded with
the connection, and a startup file that reads stdin itself breaks the
handshake either way — it used to eat the marker's turn and hang, and now
eats the `HELLO` — so neither is a case acs supports (§3, restricted
shells).

## 4. Remote side

### 4.1 Session directory and naming

- Directory: `$ACS_SOCKET_DIR` if set, otherwise `/tmp/acs-$UID/` — keyed by
  the numeric uid from `getuid()`, never `$USER`. Not `$TMPDIR`: it can differ
  between login paths for the same user (`pam_tmpdir`, macOS per-session
  values), and a session must be found the same way from every ssh login.
  Created `0700`; see §4.5 for how it is checked.
- Socket: `<dir>/<session>.sock`. Names keep `dsh`'s `[A-Za-z0-9._-]` rule;
  every session has one (§4.4).
- **Not `$XDG_RUNTIME_DIR`**: `systemd-logind` deletes it when the user's last
  login session ends, which would orphan every master. (On hosts with
  `KillUserProcesses=yes` the master itself is killed too — as dtach is today;
  the fix there is `loginctl enable-linger`, which `acs` should mention in its
  error when it detects a master died that way.)
- `systemd-tmpfiles` may age files out of `/tmp`. The master refreshes the
  times on its socket and `.master` file (§4.2) hourly so an age-based
  cleaner leaves them be, and re-checks both every 5 s, re-binding the
  socket if the path is gone — recreating the directory, with the same
  checks, if that went too (tmux's `SIGUSR1` recovery, made automatic). The
  re-bind takes the create lock and connect-probes whatever is at the path
  first, as a starting master does (acs-lbba).
- **A reconnect does not wait for that check.** A proxy that finds the
  socket gone starts a master, which finds the old master's `.master` lock
  held, sends it `SIGUSR1` — re-bind now — and steps aside with "already
  has a master", so the proxy retries the connect and reaches the same
  shell. Before this the old master learned of the deletion only at its
  next check, a minute later, and a client reconnecting inside that minute
  got a second master with a second shell, while the first ran on with no
  socket, reachable only by pid. A directory watch (inotify, kqueue) would
  close the same window with two platform back-ends; the prod closes it on
  demand, and the 5 s check is left only for a cleaner that took the
  `.master` file too — a whole-directory wipe.
- **A master that lost its name stands down.** After a wipe, a client
  redialling inside those 5 s starts a fresh master that takes the new
  `.master` file and socket. The old master's check then finds the name
  held by a live master and nothing can reach it again, so with no client
  attached it ends its session — logged, as it ends the user's shell —
  instead of keeping child, pty and ring for good; a client still attached
  keeps it until it leaves (acs-c152).

### 4.2 Master

- Started by the proxy when `connect()` gets `ENOENT`/`ECONNREFUSED` (stale
  socket is unlinked first). Double-fork, `setsid`, stdio to `/dev/null`, bind
  the socket **before** forking the shell, then report readiness to the proxy
  over a pipe so the proxy never races the bind (dtach's `statusfd`).
  The pipe carries one line: `ok`, `busy: <why>` when another master holds
  the name — the proxy then connects to that one — or `err: <why>`. The
  proxy goes by the token, never the words (acs-2mfo). Proxy and master can
  be different versions across an upgrade — without `/proc/self/exe`
  (macOS) the proxy execs whatever binary is at its path now — so both
  directions stay readable: the busy text
  keeps "already has a master", which proxies before the token search for,
  and an `err:` with those words, from a master before the token, reads as
  busy.
  Creation holds `flock(<dir>/<session>.lock)` so two simultaneous attaches do
  not start two masters. For its whole life the master also holds
  `flock(<dir>/<session>.master)`, with its pid inside, so a master starting
  under the same name while the socket is gone finds it, prods it to re-bind
  and steps aside (§4.1). It lets go at child exit, with the socket.
- Child: on the pty, or for a command without a terminal on pipes
  (§5.5). `$SHELL -l` in `$HOME` by default (`dsh` hardcodes `zsh -l`),
  overridable with `acs <host> [session] -- <command…>`, which runs as
  `$SHELL -c '<words joined with spaces>'` — as sshd runs a remote
  command, so quoting, pipes and globs mean what they mean to
  `ssh host …` (§7.7). That one `-c` argument is bounded as ssh's is:
  Linux execs no argument of 128 KiB or more, and a longer command is
  refused with its length and "put it in a script" rather than a bare
  "Argument list too long" (acs-5jok). Environment gets
  `TERM` and `COLORTERM` from the client's HELLO (ssh `-T` no longer sends
  `TERM`), plus `ACS_SESSION=<name>`.
  - **A session is not a login** (acs-aps). It outlives the ssh connection
    that created it, and everyone who attaches later would otherwise inherit
    *that* login's environment. `SSH_AUTH_SOCK` is the sharp one: attach to
    a session someone else created with agent forwarding, and your shell
    signs with their keys for as long as their connection lives — same uid,
    so nothing is escalated that `/proc` would not have given you, but acs
    hands it over without anyone asking. `SSH_CONNECTION`, `SSH_CLIENT`,
    `SSH_TTY`, `DISPLAY`, `XAUTHORITY`, `KRB5CCNAME`,
    `DBUS_SESSION_BUS_ADDRESS` and the `XDG_SESSION_*` pair are merely
    wrong for everyone but the creator. None can be kept accurate for one
    shell with many attachers over time, so none is passed on; anyone who
    wants an agent in there exports one.
- **Output ring**: every byte read from the pty is appended to a ring buffer
  (default 1 MiB, configurable) and given a monotonically increasing `u64`
  offset. The ring is what makes resume lossless (§5.2).
- **Backpressure**: while a client is attached, the master stops reading the
  pty once unsent bytes would overwrite ring data the client has not received —
  the same slow-link backpressure dtach has. **With no client attached** it
  keeps reading and lets the ring wrap, so a detached program never blocks.
- **One active client.** A new attach takes over and the previous client gets
  `TAKEOVER` and exits with a message. Takeover is required anyway: after a
  drop, the old connection can look alive on the server for a while. (dtach
  allows several mirrored clients; nobody uses that with `dsh`, and two
  terminals fighting over the window size is worse than a clean handover.)
  Takeover is silent only when the new client has the **same client
  identity** as the attached one; otherwise it needs confirmation (§4.5).
- **Resize**: `TIOCSWINSZ`, which makes the kernel `SIGWINCH` the foreground
  group when the size changes. To force a redraw when the size is *unchanged*
  (fresh attach), signal `tcgetpgrp(pty)` with `SIGWINCH` directly — dtach's
  `-r winch`.
- **Child exit**: the master reaps it, sends `EXIT{status}` to the client,
  unlinks the socket, and exits.
- **Nobody came**: a master that has no child 30 s after it started, and no
  connection open, unlinks its socket and exits. A new connection has 10 s
  to send its first message (`HELLO`, `STATUS` or `KILL`) or it is dropped,
  so one that never speaks cannot keep a childless master — and its line in
  `acs list` — alive (acs-3anc). Once it has spoken it may wait: a client
  answered `BUSY` stays connected while its user decides.
- **Kill** (`x`, §6): `SIGHUP` to the child's process group, then `SIGKILL`
  after 3 s if it is still alive; then as child exit.
- **Instance id**: a random `u64` minted at creation and sent in `WELCOME`, so
  a client resuming into a *new* master with the same name (the old session
  ended and something recreated it) is told so instead of being handed offsets
  from a different stream.

### 4.3 Proxy

`acs _proxy <session> [--create] [--proto N]` — connect (or start and connect)
the master, then splice bytes both ways until either side closes. It reads
nothing from the client until `ACS-READY` is out, which is what lets the
client send its `HELLO` ahead of the marker (§3): the frame is normally
waiting in the pipe by the time the proxy looks. It does not
parse frames beyond checking the protocol version in the HELLO. Whatever
arrived after that HELLO goes to the master ahead of the splice — complete
frames re-encoded, and the bytes of a frame that had only half arrived as
they are, so the master's decoder never sees a frame without its head. `acs _proxy
--list` enumerates `<dir>/*.sock`, sends each master `STATUS`, and prints name,
attached/detached, whether the command runs on pipes (§5.5), the client
identity attached (or last attached), created-at,
idle time, child command, and size. Idle time is how long since someone
last typed into the session: the command's output does not count, nor
does an attach, so a detached session whose program keeps redrawing (an
agent's TUI, `top`) shows how long it has been unattended, not `0s`. Sockets that
refuse connections are reported stale and removed — no `ps` parsing.
If the directory cannot be read, an `ERROR` ends the list, and `acs list`
reports that host as failed rather than as having no sessions.
`acs _proxy --pick` serves the session menu (§4.4) on the session's own
connection. After `ACS-READY` it sends the list as `--list` does, one
`STATUS_REPLY` per session, closed by `LIST_END`, since the connection
stays open. If the directory cannot be read, an `ERROR` takes the place of
`LIST_END` and the proxy ends, and the menu shows that error (acs-5jrq).
It then reads the client's frames:

- `END_SESSION <name, identity, force>` (the menu's `x`): it sends that
  master `KILL`, as `x` inside the session does, **carrying the identity
  and `force` the frame brought** (acs-fbo). Ending a session is as large a
  step as taking it over, so it goes through the same gate: a session
  another identity is attached to answers `BUSY`, which becomes an `ERROR`
  (code 6, `BUSY`) naming them rather than a dead session — at once, since
  the master keeps that connection open for a forced retry and no EOF
  follows (acs-wwy0). Before that, a five-byte frame
  from any process of this uid ended any session, and a connection that had
  just been refused with `BUSY` could destroy the very session it was
  denied. It does **not** attach on the way — that would send the attached
  client `TAKEOVER`, and the session is about to end, not change hands. It
  then waits until the master has exited — it
  holds the connection open until then, at most the 3 s kill grace and
  some, 10 s in all — then sends the list again, after an `ERROR` frame if
  the session was not there or did not end. Only the user's own masters can
  be reached (the per-uid directory and the peer-uid check, §4.5), so
  nobody else's session can be ended this way.
- `HELLO`: the session and mode the client settled on, as the proxy's own
  arguments give them on a plain session call; an empty name with `create`
  is a new numbered session, chosen under the directory lock as `--new`
  does. The proxy connects to or starts that master and from there is the
  ordinary relay, the HELLO checked and forwarded as usual. It prints no
  second marker.
- End of input (the user left the menu): it exits, starting nothing.
  Anything else is an `ERROR` (bad request).

`acs _proxy --pick --eager` (acs-xvg), which plain `acs <host>` dials, takes
the client's first frame as a `HELLO` sent ahead of the marker, as a
session call's is (§3): the one for the session the client would make with
nothing detached — `main` (or `$ACS_DEFAULT_SESSION`), attach-or-create.
The proxy reads it after the first list. If that list has **nothing
detached**, it attaches that `HELLO` at once — under the name it carries,
or, when a session already has that name, a new numbered one, exactly as
the client names it from the same list (§4.4) — so the `WELCOME` follows
`LIST_END` and the attach costs no round trip of its own. Otherwise the
`HELLO` is moot and the menu goes on as above; any first frame but a
`HELLO` is an `ERROR` (bad request). `acs list <host>` and the menu over
every host dial plain `--pick`, since they show the menu whatever is
detached. The client and the proxy are always the same version — the
remote command runs exactly the client's own (§8) — so a client never
meets a proxy that would take the early `HELLO` for the user's choice.

### 4.4 Session names and getting back in

"Reconnect" covers two different situations, and only one of them needs you to
know anything:

- **Resume** — the link dropped but the local `acs` process is still running.
  That process already holds the host, the session name, the master's
  instance id and the output offset, so it redials and resumes by itself
  (§5.2, §5.3). You never type a name. This is what "reconnect on by default"
  means.
- **Re-attach** — the local client is gone: you pressed `d`, closed the
  terminal window, rebooted the laptop, or the client was taken over. A new
  client has to name the session, so every session always has a name.

| Command | Session |
| --- | --- |
| `acs <host>` | a detached session picked from a menu; with none detached, a new one — `main` (or `$ACS_DEFAULT_SESSION`, §4.5) if that name is free, else as `--new` |
| `acs <host> <name>` | `<name>` — attach, or create it if absent |
| `acs <host> --new` | a new session named with the lowest free number: `1`, `2`, … (picked under the directory lock, so two `--new`s never collide) |
| `acs list <host>` | list sessions: name, attached/detached, idle time, command; in a terminal, the session menu below whatever is detached |
| `acs list` | the same for every host alias at once, with a HOST column; in a terminal, the session menu over every host (§7.3) |

So the unnamed case is covered two ways: plain `acs <host>` offers what is
there to get back into, and `--new` gives short numeric names (as tmux
does) for when you want a second session without inventing a name.

**The session menu.** Plain `acs <host>` dials its session connection
with `_proxy --pick` (§4.3) and gets the host's sessions on it first. The
menu, ending sessions with `x`, and the attach all go over that one
connection: one ssh handshake (and one hardware-key touch) from the list to
the session, where a separate `_proxy --list` side call used to cost a second
(decision 8). Then:

- **No session detached** (none at all, or all attached elsewhere): a new
  session, without a menu — named `main` (or `$ACS_DEFAULT_SESSION`) if no
  session has that name, otherwise the lowest free number, as `--new`.
  A command running on pipes (§5.5) does not count as detached: no
  terminal can attach it, so it is *piped* in the STATE column, whether its
  client is linked or not, and the menu hides it with the attached
  sessions — `.` shows it, Enter on it says it cannot be attached, and `x`
  ends it (acs-km7x). `StatusInfo::offered` is the one test, used by the
  client and by `_proxy --pick --eager` alike.
  It costs no round trip after the list (acs-xvg): the `HELLO` for it went
  ahead with the dial, and `_proxy --pick --eager` attached it on finding
  nothing detached (§4.3), so the list and the `WELCOME` arrive together.
  A host without acs of the client's version has it installed on the pick
  connection first (§8), and the list follows.
- **Some detached**: a menu (`menu.rs`, a pure state machine from keys to
  choices; `pick.rs` drives it), drawn on the **alternate screen** so that
  leaving it — by any way, including a fatal signal or a panic, through
  the same emergency restore as raw mode (§7) — puts back exactly what the
  terminal showed:

  ```text
  acs: detached sessions on devbox

       NAME  STATE     WHO           IDLE  AGE  COMMAND
  > 1  main  detached  (michel@mbp)  4m    1d   /bin/zsh -l
    2  work  detached  (michel@mbp)  2h    3d   htop
    n  new session
       exit

  1-9, or ↑↓ jk and Enter: attach   .: all   x: end   n: new   Esc: leave
  ```

  The cursor's row is reversed in a bar as wide as the widest row listed
  (or the terminal, if narrower), so it keeps its width from row to row;
  widths are in terminal columns, a wide character counting two.

  The key bar at the foot (`menu.rs` `keys`, acs-7zb) names **only the
  keys that act on the row under the cursor**, and names Enter for what it
  does there. A session row reads as above; *new session* and *exit* drop
  `x` and `n`, which do nothing there:

  ```text
  1-9: attach   ↑↓ jk: move   Enter or n: new session   .: all   Esc: leave
  1-9: attach   ↑↓ jk: move   .: all   Enter or Esc: leave
  ```

  `1-9` is dropped when no session is listed, and `↑↓ jk` when *exit* is
  the only row — the menu of every host before any host answers.

| Key | Effect |
| --- | --- |
| `1`–`9` | attach that session at once; with more than nine, the rest have no number and are reached with the cursor |
| ↑ ↓, `k` `j` | move the cursor (it stops at the ends); a short screen scrolls to keep it in view |
| Enter | attach the session under the cursor; on *new session*, create one (named as above); on *exit*, leave |
| `n` | create a new session — on a session row (its host, in the menu of every host), or on *new session*. Elsewhere it does nothing but say where it acts |
| `.` | show attached sessions too, and commands on pipes (*piped*, which cannot be attached), or hide them again. Picking an attached session asks `session 'x' is attached from alice@laptop — take over? [y/N]`; `y` attaches with `force`, the `--force` path of §4.5 (and `--force` on the command line skips the question) |
| `x` | end the session under the cursor, after `end session 'x'? y (or x) ends it`: `END_SESSION` on the menu's connection (§4.3), then the menu shows the sessions left and what happened. Off a session row it does nothing but say what it ends |
| Esc | leave, exit status 0 — at any point, a question pending or not. A lone ESC waits 100 ms for the rest of an arrow key's sequence (as the session's input does for an incomplete sequence, §6.3), so it is never taken for one |
| Ctrl-C | leave, exit status 130 |

- **Without a terminal** — stdout not a tty (stdin must be one anyway,
  §7) — there is no menu and no list call: plain `acs <host>` attaches
  `main` (or `$ACS_DEFAULT_SESSION`), creating it if absent, as before
  the menu.
- The list and the attach reach the **same machine**: an alias
  (`[user@]<alias>`, §7.3) is resolved once, before the list, and the
  first connection uses that resolution; only a redial resolves again.
- A host that cannot be reached, or answers the list with garbage, fails as
  `acs list <host>` does (255, or 1), with the same message. The first
  connection's deadlines (§5.3) apply: to its marker, then to each list.
- A host **without acs of the client's version** answers the pick call
  with `ACS-NEED`, as any call, and acs is installed **on that same
  connection** (acs-6k2, §8.1): the `HELLO` that went ahead is sent again
  after the install, and the list and the menu follow as on any host.
  Such a host is not necessarily fresh: the socket directory is the
  user's, not the version's, so sessions an older acs left — a client
  upgraded since, or the same user coming in from another machine after
  the first one died — are listed and offered like any other. The pick
  once left the install to the session call, which attached `main` by
  name, and a session detached under that name came up with no menu at
  all. `install_on_remote: false` fails the pick as it fails a session
  call (§7.2). Ending a session from the every-host menu never installs:
  a host without acs has nothing to end.
- A session picked from the menu is attached with `attach-or-create`: if
  it ended in the meantime, the client says `new session '…'` as it would
  for a typo.
- The connection **sits idle** while the user reads the menu: no liveness
  pings run before `WELCOME` (§5.3). If it has died meanwhile — the attach
  on it is lost before any `WELCOME` — the client dials the chosen session
  once more with the ordinary session call instead of giving up. Redials
  later always use that call too: they know the session.

To keep a session findable, the client says what it did **outside** the
session's byte stream — on stderr, before raw mode starts or after the
terminal is restored:

- When it **creates** a session (by `--new` or because the name did not exist):
  `acs: new session 'mian' on devbox`. A typo in a name therefore shows up
  immediately instead of as a mystery session in a later `acs list`.
- When it **ends without the session ending** (detach, takeover, reconnect
  abandoned with `d`):
  `acs: detached from devbox/2 — reattach with: acs devbox 2`.
- Inside the session `ACS_SESSION=<name>` is set, so the shell prompt or
  `echo $ACS_SESSION` can show it.

If you still lose track, plain `acs <host>` shows what is detached there,
`acs list <host>` shows everything, and `acs list` does for every host
in the configuration. `acs <host> <name>` never depends on what else
happens to exist; plain `acs <host>` now does, on purpose (§12, decision 7).

### 4.5 Multiple users on one host

Nothing on the remote is shared between invocations except the filesystem:
no system daemon, no root, no shared socket, no port. Each master belongs to
the user who started it. Two cases need care.

#### Different Unix accounts — isolation

| Concern | Handling |
| --- | --- |
| Session names collide (`main` for everyone) | One directory per uid: `/tmp/acs-1000/main.sock` and `/tmp/acs-1001/main.sock` are unrelated |
| Another user pre-creates `/tmp/acs-<my uid>` (squatting, or a symlink to redirect sockets) | After `mkdir` (or on `EEXIST`), `lstat` the path: it must be a real directory, not a symlink, owned by my uid, mode `0700`. Otherwise refuse with an error naming the owner, and suggest `ACS_SOCKET_DIR`. The sticky bit on `/tmp` stops others from deleting it once it is mine |
| Another user replaces a directory above mine (a pointed `ACS_SOCKET_DIR`) | Every directory the path passes through must be mine, or root's and either not writable by group or other or sticky (acs-hjk). Another user's directory is refused whatever its mode, even `0755`: its owner can rename what is in it, and chmod it first if need be (acs-9imr). That keeps every legitimately shared tree working — `/`, `/tmp`, `/home`, `/var`, `/run/user`, macOS's `/Users` and `/var/folders/<xx>` are root's, and the home directory, `/run/user/<uid>` and `$TMPDIR` below them are the user's — and refuses a directory under someone else's home or a service account's tree; as root, only root's directories pass. The parent is resolved link by link as the kernel does, so a symlink's target and the target's ancestors are what is judged, never the link's own `0777`: root's `/home -> var/home` is fine, a writable directory behind a link is not. A link must be mine or root's — its owner could remove it and point a new one anywhere (acs-vqdo) |
| Another user connects to my socket | The directory is `0700`, and additionally the master checks the peer's uid on every accepted connection (`SO_PEERCRED` on Linux, `getpeereid` on macOS) and closes anything that is not its own uid. `root` can always get in; nothing can stop that |
| Binaries | Installed per user under `~/.local/share/acs/` (§8); no user runs another's binary |
| `x` kills something else | The master signals only its own child's process group |
| Session names visible to others | `ps` shows `acs _master <name>` to other users unless `/proc` is mounted with `hidepid`; the name is not a secret, but that is where it shows |

#### One account, several people — no accidents

On edge devices and shared lab boxes several people often log in as the same
account (`root`, `ubuntu`). There is no security boundary between them — the
same uid can always read the same sockets — so the aim is only that nobody
steals or breaks someone else's session **by accident**:

- **Client identity.** `HELLO` carries a display identity,
  `<local user>@<local hostname>` (for example `michel@mbp`), overridable with
  `ACS_IDENTITY`. The master records it for the attached client and for the
  session's creator. It is asserted, never checked, so the master holds it to
  128 characters and strips anything that could steer a terminal before
  storing it (acs-ovq, acs-w1z) — it ends up in someone else's `acs list`.
  An **empty** identity is *unknown*, and matches nothing: not another
  name, and not another empty one. It used to short-circuit the comparison,
  so a client that simply left `ACS_IDENTITY` unset turned the question off
  for everyone — while it was attached, anyone took the session silently and
  `acs list` showed a dash where a name belongs.
- **Every attach, takeover and kill leaves a trace** (acs-ovq), in
  `<session>.log` beside the socket in the per-uid `0700` directory, written
  `0600` and never read back by acs. One line each: the time, what happened,
  the identity that asked, and the uid and pid the kernel reports. This model
  draws no security boundary inside one account, which is a fair trade — but
  it left no record either, and a boundary one chooses not to draw is a
  different thing from one nobody can see across. The line is written
  whatever `ACS_MASTER_LOG` is set to; the debug log is for debugging.
- **Takeover across identities needs confirmation.** If the session is attached
  by a different identity, the master answers `BUSY{identity, since}` instead
  of `WELCOME`, and the client asks on the terminal:
  `session 'main' is attached from alice@laptop since 10:02 — take over? [y/N]`.
  `--force` skips the question; without a terminal the attach fails. The same
  identity (your own dropped connection, your own second terminal) takes over
  silently as before.
  - **Agreement is spent by the attach it was given for** (acs-y5r). A `y`,
    or a `--force` on the command line, applies to the attach in front of
    the user and is then cleared, rather than riding along on every later
    redial for the life of the process. It is agreement about *the person
    who was attached at that moment*: hours later a dropped link may come
    back to find somebody else there, and that is a new question. A redial
    that meets a different identity therefore asks again.
- **`acs list` shows who** is attached and who created each session, so picking
  another name is easy.
- **Default name per person** when an account is shared: `ACS_DEFAULT_SESSION`
  (e.g. set to `$USER` in each person's local shell) replaces `main` as the
  name plain `acs <host>` gives a new session, and as what it attaches
  without a terminal for the menu (§4.4). `main` stays the default
  otherwise, for `dsh` compatibility. The menu itself shows every detached
  session, with who last had each, and asks before taking over an attached
  one.
- **Different `acs` versions side by side.** Binaries are installed per
  version (§8), so a colleague with a newer or older client never overwrites
  the binary your sessions run on, and two clients never ping-pong upgrades.

## 5. Protocol

### 5.1 Frames

Length-prefixed, same format on the ssh leg and the unix-socket leg:

```text
+--------+-----------+-----------------+
| type u8| len u32 BE| payload[len]    |
+--------+-----------+-----------------+
```

| Type | Dir | Payload |
| --- | --- | --- |
| `HELLO` | c→m | proto version, session, mode (`attach`/`create`/`attach-or-create`), client identity, `force` flag, `TERM`, `COLORTERM`, cols, rows, xpixel, ypixel, optional `resume{instance, output_offset}`, `pipe` (a trailing byte, only when set: the command runs on pipes, §5.5) |
| `BUSY` | m→c | identity attached and since when; the client may retry `HELLO` with `force` (§4.5) |
| `WELCOME` | m→c | proto version, instance id, current output offset, `created` flag, `resumed` / `gap` / `fresh`, input sequence (bytes written to the pty so far — input sequence numbers count in the master's stream, so clients taking turns never collide) |
| `DATA` | m→c | `u64` offset of first byte, then raw pty bytes — on pipes, the ring's stream records (§5.5) |
| `INPUT` | c→m | `u64` sequence of first byte, then raw bytes for the pty; on pipes, no bytes is the end of input at that sequence (§5.5) |
| `ACK` | both | m→c: highest input sequence written to the pty; c→m, on pipes only: the output offset written out (§5.5) |
| `RESIZE` | c→m | cols, rows, xpixel, ypixel |
| `PING` / `PONG` | both | `u64` nonce |
| `DETACH` | c→m | — (on pipes, after `EXIT`: the EXIT arrived, §5.5) |
| `KILL` | c→m | identity, `force` (acs-fbo). From the attached client, or from the proxy for the menu's `END_SESSION` before any HELLO; either way a session another identity is attached to answers `BUSY` unless `force`, and the master holds an outside killer's connection until it exits (§4.3) |
| `EXIT` | m→c | child wait status |
| `TAKEOVER` | m→c | — (another client attached) |
| `STATUS` / `STATUS_REPLY` | proxy↔m, proxy→c | session metadata for `acs list` and the session menu; `pipe` (a trailing byte, only when set: the command runs on pipes, §5.5) |
| `ERROR` | m→c | code, message |
| `END_SESSION` | c→proxy | session name: end it, then list again (`_proxy --pick`, §4.3) |
| `LIST_END` | proxy→c | — the `STATUS_REPLY` frames before it are the whole list (`_proxy --pick`) |

`END_SESSION` and `LIST_END` pass only between a client and a proxy of
its own version (§8), never to a master, so they need no protocol version
of their own.

Pty bytes are carried as opaque payload and written verbatim; framing is
invisible to the terminal. That is the unfiltered guarantee, restated in wire
terms.

**It covers the session's stream, and nothing else.** The strings acs draws
its *own* interface from — a session name, the identity attached to it, the
command it runs, the message of an `ERROR` frame — were chosen by the remote
host, and the listing, the session menu, the takeover question and every
`acs:` note are acs's drawing rather than the program's output. Printed raw,
one of them can move the cursor and erase its neighbours, so the row read as
`trusted-host  main  detached` need not be the row the cursor is on, and
`acs list` asks *every* alias, including hosts the user never meant to open a
session on. A sequence the terminal answers is worse still: the reply lands on
the client's stdin and becomes input to whichever session is attached next.

So every such string passes through `safe::display` (`src/safe.rs`) on its way
to the terminal, which replaces the C0 and C1 controls and the bidirectional
overrides with `?` and caps the field's length. Clipping by display width is
not enough on its own: `ESC` is one column wide, and truncation can cut a
sequence in half. Session names are held to the grammar of §4.1 on the way
**in** as well as out, so a `WELCOME` or `STATUS_REPLY` carrying anything else
is a malformed frame and is refused, exactly as bad UTF-8 is.

### 5.2 Resume

```mermaid
sequenceDiagram
    participant C as client
    participant M as master
    C->>M: HELLO(resume: instance I, offset 48210)
    alt same instance, 48210 still in ring
        M-->>C: WELCOME(resumed)
        M-->>C: DATA(48210, ...bytes missed during the drop)
        Note over C: terminal state is continuous — no clear, no redraw
    else same instance, 48210 already overwritten
        M-->>C: WELCOME(gap)
        Note over C,M: client clears screen, master forces SIGWINCH redraw (dtach behaviour)
    else different instance
        M-->>C: WELCOME(fresh, created)
        Note over C: "session was restarted", then as a fresh attach
    end
    C->>M: INPUT(seq, unacked bytes typed before the drop)
    C->>M: INPUT(seq', Ctrl-L) unless turned off
```

- **Output**: the client records the offset of the last byte it wrote to its
  stdout. On reconnect the master replays from there. The local terminal has
  seen exactly the stream it would have seen without the drop, so its state —
  alternate screen, modes, scrollback — is correct with no redraw.
- **Input**: the client keeps bytes sent but not yet `ACK`ed and resends them
  on resume; the master discards any sequence it already wrote, so nothing is
  typed twice. The `ACK` counts what the pty has **taken**, not what the
  master has queued for it, since that is what the client may forget: input
  still queued when the terminal hangs up is dropped and its sequence goes
  back, so the next resume sends it again. `WELCOME`'s input sequence is the
  same count. Keys typed **while the client knows the link is down** are
  dropped rather than queued: blind typing into a frozen screen replayed
  seconds later is how accidents happen. (Command-mode keys still work — §6
  — which is why what ends the wait early matters: only a change to this
  machine's own network does, §5.3.)
  That includes the redial itself. Until ssh asks for the terminal, acs
  reads the keys of a redial itself — command keys honoured, the rest
  dropped, §5.3 has how — and once ssh has asked, the terminal is back in
  cooked mode for ssh's prompt and stdin is ssh's (acs-8ax). Either way,
  what reached the terminal and was not read is discarded when raw mode
  resumes on `WELCOME` (`TCSAFLUSH`), and the takeover question discards it
  before asking; a passphrase typed at ssh's prompt is read by ssh alone,
  never by acs, and never echoed. A Ctrl-C there ends the client with the
  status line blanked and the title popped, as any fatal signal does — read
  by acs as the cooked terminal's interrupt key before ssh has asked, and
  delivered to ssh, whose death by it ends acs, once ssh has the terminal.
- **Fresh attach** (new client, e.g. after an explicit detach or from another
  machine) does **not** replay the ring: the local terminal's state is unknown,
  and replaying mode-changing sequences into it is unsafe. It behaves like
  dtach: clear screen, set size, force redraw.
- **Ctrl-L after reconnecting.** Whenever the client attaches to a session
  that was already there — a resume (lossless or after a gap), a re-attach
  by a new client, a takeover — it sends the program one Ctrl-L (`0x0c`),
  which shells and most full-screen programs take as "repaint the screen".
  Not to a session it has just created (`WELCOME` says `created`): a new
  program has nothing to repaint.
  - It is **input**, not a terminal operation: an `INPUT` frame queued
    right after `WELCOME`, behind the resent unacked bytes and ahead of
    anything typed from then on — so the program sees the keys in the order
    they were typed, with the Ctrl-L where the reconnect happened. Being
    input, it is tracked like a key: if the link drops again before the
    `ACK`, the next resume resends it and the master's dedupe writes it
    once; that resume then adds its own.
  - It is **added** to the redraws above, not instead of them: a fresh
    attach or a gap still clears the screen and gets the master's
    `SIGWINCH`, and a resume after a status line still sends the two
    `RESIZE` frames (§5.4). Programs that ignore Ctrl-L repaint as before;
    a shell at its prompt, which redraws at most its own line on
    `SIGWINCH`, now clears the screen and repaints its prompt.
  - Never **inside a bracketed paste**: the client follows the paste
    markers in the input it has sent (`keys::PasteTracker`), and when the
    drop cut a paste off after its `CSI 200 ~` but before its `CSI 201 ~`,
    the Ctrl-L is left out — it would land in the pasted text.
  - A program reading raw input receives a form feed, and a line-reading one
    a `^L` at the start of the next line; vim in Insert mode inserts it.
    Hence the switch: `redraw_on_reconnect: false` (§7.2), globally or on an
    alias (§7.3), and `ACS_REDRAW_ON_RECONNECT` over both (`0` off, `1`
    on). The environment wins, then the alias's own setting, then the
    global one; the default is on.

### 5.3 Liveness and reconnect

- Each side sends `PING` after 3 s of silence. The client declares the link
  dead after **10 s** with no frame received, kills its ssh child, and redials.
  Drop detection falls from dsh's 45 s to 10 s — and to **2 s** when this
  machine's own network changed under the link, which is the one moment acs
  has independent evidence that the silence means something (acs-ft1,
  below).
- **Bytes count, not only decoded frames**: anything read from the link marks
  the host heard. Writing output to the terminal blocks while the terminal is
  not reading (an emulator stalled, flow control), and the frames read in that
  time are only decoded on the next pass — so judging by the last decode alone
  turned a stalled terminal into a lost link, with `PONG`s waiting in the pipe.
  The one exception is the deadline a network change brings forward, which
  only its own `PONG` clears (acs-br2, below): there the bytes in the pipe may
  be older than the question. A stalled terminal is kept from turning into a
  lost link there another way — the time spent blocked writing to it is not
  counted against that deadline (acs-spd, below).
- The master does the same for its attached client, which answers `PING`
  with `PONG`: a client silent for 10 s is dropped, freeing the pty from
  its backpressure (§4.2). Without it a client that vanished without closing
  — a laptop powered off, no FIN reaching the host — would hold the session
  for sshd's keepalive period, the program stalled once the ring filled.
  Output queued ahead of a `PING` is capped (64 KiB), so a live client
  answers in time; one that does not only costs a resume.
  **Silence the master caused is not counted** (acs-009c): past 1 MiB of
  input the pty has not taken, the master stops reading the client's
  socket, `PONG`s and all, and a program that reads nothing — a paused
  pager, a blocked pipe — keeps it there as long as it likes. While that
  mask holds the client's silence does not age; the dead interval counts
  from when the master reads again.
- Reconnect is **on by default**: the protocol distinguishes a clean end (`EXIT`,
  `DETACH` acknowledged, `TAKEOVER`) from a drop, so there is nothing to guess.
  `--no-reconnect` restores `dsh`'s default behaviour.
- **The first redial goes at once** (acs-iyq). Only the attempts after it
  wait: backoff 1 s → 30 s, reset after a connection that served 30 s (as in
  `dsh`; counted from its `WELCOME`, so a redial that spends its own 30 s
  timeout on a host that accepts and then says nothing never resets it —
  acs-omt2), plus an immediate retry when this machine's own network changes
  (Wi-Fi switch, laptop wake) where the platform exposes that cheaply — that
  retry *is* the immediate attempt, so the backoff resumes at its base rather
  than handing out a second dial with nothing in between. A drop has already
  cost 10 s of silence before it is a drop at all (§5.3), and most of them
  are momentary, so a wait before looking once put a second on every resume
  to buy nothing; a host that is really gone refuses the attempt (or times
  out, below) and the backoff starts from there. It cost something for a
  while: the offline wait was the only place the command keys were
  honoured (§5.4), so the second between a drop and the first dial stopped
  being one in which `d` detaches. A redial honours them too now (acs-8ax,
  below), so it costs nothing.
- **What counts as a network change** (acs-6p8). The watcher
  (`netwatch.rs`) has two halves, and the socket is only the first: a
  `PF_ROUTE` (macOS) or `NETLINK_ROUTE` (Linux) message says the kernel
  touched the network, which on a laptop it does the whole time — an
  unrelated interface appearing, a VPN churning its routes, an interface
  flapping while the link's own path is untouched, an IPv6 probe. What
  makes a hint a *change* is the second half: the set of networks this
  machine could dial from — every up interface's address with its prefix,
  loopback and link-local left out (§7.3's `getifaddrs`) — differing from
  the set as of the hint before it. A hint that leaves them as they were
  ends nothing, and the wait runs to its deadline.
  - Why it matters beyond tidiness: cutting the wait short starts a
    redial, and keys typed into a redial are discarded (§5.2). Reporting
    every hint meant a laptop redialled over and over through one outage,
    so `d` typed while disconnected did nothing at all — the opposite of
    what §5.2 and §5.4 promise. It also made three of the reconnect tests
    fail together, at random, on whatever the developer's own network was
    doing.
  - What it costs: a change that this machine's addresses do not show —
    the same lease on a different physical path, a change upstream — no
    longer shortens the wait. The backoff does that instead, within 30 s.
    Joining a network, waking, a VPN coming up or going away all move an
    address, so the case the watcher exists for is as fast as it was. Two
    changes inside two seconds are still one redial (`early_every()`,
    `ACS_EARLY_MS`).
  - **The networks held move when a caller acts, not when it reads**
    (acs-0n8). `changed()` hands out a `Change`; the set it was judged
    against is replaced by `Change::acted` and nowhere else. The two
    callers that cannot always act — the offline wait inside its rate
    limit, and a handshake on a change it lets pass (acs-xo1, below) —
    drop it instead,
    and the next hint about the same move names the same change rather
    than being answered "not a change" against a set that has already
    moved. Before this the hint was spent either way: the change was not
    deferred but lost, and only a covering deadline recovered it (the dial
    timeout, the backoff). It is the one way a hint can go missing, which
    made it the standing suspect whenever something that should have
    reacted did not.
    - **Nothing is queued by that**, so acs-6p8's storm stays fixed: a
      change is not a message in a box, it is `local_networks()` compared
      against the last set anybody acted on, made afresh on each hint.
      Four changes with nobody acting are one change when somebody does,
      and the rate limit is untouched — a flapping interface still costs
      at most one redial per `ACS_EARLY_MS`, exactly as when the change
      was thrown away.
  - The tests drive both halves rather than the developer's laptop:
    `ACS_NETWATCH_FIFO` is the hint (one per write) and `ACS_NETWATCH_NETS`
    a file of the machine's networks, one CIDR per line. The harness points
    every other client at a watcher path that does not exist, so no test
    but the watcher's own is exposed to the host's network. Both are read
    once, by `NetWatch::new`, and held on the watcher (acs-r1k); the unit
    tests hand the watcher their paths directly, so no test in that binary
    sets the environment and none can race another over it.
  - **The platform half is the kernel's, and on Linux the kernel does it**
    (acs-4i2). Everything above tests the *decision*; what neither stand-in
    can say is that a real roam emits a message the socket is subscribed to
    **and** moves an address `local_networks()` reports — and both have to
    hold or the feature is dead with nothing to show for it.
    `tests/netns.rs`, a step of `scripts/test_linux.sh` with
    `CAP_NET_ADMIN`, creates a dummy interface in the container's own
    network namespace, brings it up, gives it an address and tears it down
    again. Nothing in the test ever writes to the netlink socket, so a
    descriptor that becomes readable after an `ip` command is the kernel's
    own multicast; it is polled for before every decision, which is what
    separates a watcher that saw nothing from one that saw something and
    judged it. Both cases are covered against the real kernel: a bare
    interface is a message and not a change, an addressed one is both.
    macOS `PF_ROUTE` has no equivalent — a Mac's network cannot be moved
    from inside CI — and stays a by-hand item in
    [VERIFICATION.md](VERIFICATION.md).
  - **`-v` says what every hint was worth**, because the interesting
    failure is silent (acs-4i2). A watcher that is working while nothing
    moves and a watcher that has stopped emitting are the same thing seen
    from outside, and the second now costs more than a slow redial: since
    acs-ft1 it also removes the evidence that shortens the dead-link
    timeout on a wake. So `netwatch.rs` writes one line per hint —
    `network changed: <old> → <new>`, `network hint: still on <nets> — not
    a change`, or, on macOS where the filter can reject everything read,
    `network: N bytes from the kernel, no address or interface message`.
    A change that is read and not acted on adds `network change not acted
    on — the next hint reports it again`, so a reader who sees a change
    named and no redial follow is not left guessing whether it was spent
    (acs-0n8). The lines read the decision and are no part of it: they
    touch neither the networks held nor the rate limit, and the tests that
    assert the decision run beside the ones that assert the text.
- **A network change while the link is up shortens the dead-link timeout;
  it does not redial** (acs-ft1). The watcher is polled by the serving loop
  too, not only by the offline wait, because the two cases a laptop
  actually has — a Wi-Fi switch and a wake from sleep — change the network
  *while acs believes it is connected*, and the connection they break
  neither closes nor errors: it simply goes quiet. Waiting out the full
  10 s for silence that is already certain is the delay this removes.
  - What happens is a **question, not a redial**: a `PING` goes out at once
    and the host has `ACS_NETCHECK_MS` (**2 s**) to answer it. If it does,
    the change cost nothing whatever: the link stands, and no byte of what
    was typed is anywhere near a `WELCOME`. If it does not, the link is dead
    and the redial of the rule above follows, which is immediate, so a real
    drop is replaced in 1–2 s rather than 10.
  - **The answer is the `PONG` for that `PING`, and nothing else**
    (acs-br2). This is the one place in this section where a byte from the
    host is *not* proof that it is there, and it took a test failing only
    on a loaded machine to see why: the frames already in flight when the
    network moved were written before it moved. They are the frozen link's
    last gasp. A client that has just lost the CPU — a laptop waking is
    exactly that — reads them in the same pass of its poll that sends the
    `PING`, so by the clock they arrive *after* the question was asked
    however stale they are, and taking them for the answer left a link that
    was already gone standing for the whole `ACS_DEAD_MS`. A `PONG` for an
    earlier `PING` is refused on the same ground: it came back over the
    path that has gone. The nonce is the `PING`'s own timestamp, so the
    match is a comparison and costs nothing.
  - **Time blocked on the terminal is not the host's** (acs-spd). The rule
    above took away what used to cover a terminal that stalls *while the
    question is outstanding*: the `PONG` sits unread in the pipe behind
    output the client cannot write, and stale bytes no longer answer for
    it. So the deadline moves out by every millisecond the client spends
    in a write to the terminal once the `PING` has gone — the link was not
    slow, the terminal was — and a stall like that costs no redial, as
    acs-7k7 settled for `ACS_DEAD_MS`. It is the honest measure rather than
    decoding ahead of the tick: what the deadline asks is how long the
    host took, and only the time the client could have been reading
    counts. Two things it leaves alone. A terminal already stalled when
    the network moves is acs-br2's case — the client is blocked and sees
    the change only afterwards, so the question is asked after the stall
    and the bytes then read still answer nothing. And the dead interval
    stays the outer bound: a write that never returns is acs-7k7's, not
    this.
  - **Why not redial on the change itself.** Keys typed into a redial are
    discarded (§5.2), so a redial the link did not need is directly
    user-visible: the session blinks, the screen repaints and what was
    being typed at that moment is gone. A change the link survived is
    common — a VPN coming up, a second interface appearing, a phone
    tethering while Wi-Fi keeps working — and on those the address moves
    while the path does not. Probing costs one frame and makes the
    difference observable instead of guessed at.
  - **Bounded by the dead interval either way.** `ACS_NETCHECK_MS` only
    ever brings the deadline *forward*: a change cannot extend a link past
    `ACS_DEAD_MS` of silence, and a second change while the question is
    outstanding is the same question — a flapping interface neither pushes
    the deadline out nor spends another round trip. (The offline wait's own
    rate limit, `early_every()`, is separate and untouched: that one guards a
    redial, this one a ping.)
  - **The wake case needs this, not a shorter `ACS_DEAD_MS`.** The client's
    clock is monotonic and stops with the machine (`sys::now_ms`), so the
    hours a laptop spends asleep are not silence that anything measured:
    on wake the 10 s window starts from zero however long the sleep was.
    The address that moved is the only evidence available at that moment,
    and it is what this uses.
- **The dead interval stays a fixed 10 s — not shorter, not scaled by the
  round trip** (acs-vq1, decision 12). Decided 2026-10-28 with acs-pgn's
  per-phase timings in hand. The case a shorter interval would speed up is
  narrow: silence that netwatch did not explain (no address moved) and
  that is not a closed connection (a `FIN` or `RST` ends the link at once,
  with no timeout involved), on a path where a *new* connection would
  succeed while the old one cannot.
  - **Most such silence is a blip the old connection survives.** TCP
    retransmits, so a path that is gone for a few seconds and comes back
    resumes the link with nothing lost and nothing redialled; with 10 s and
    a `PING` every 3 s, a blip up to about 7 s costs nothing. A shorter
    interval turns those into redials, and a redial cannot succeed before
    the path is back either — it fails, and the backoff starts climbing
    while the old connection would simply have carried on.
  - **A false alarm is not free.** It is a redial: keys typed into it are
    discarded (§5.2), the screen repaints, and the dial is a full ssh
    handshake, since a redial does not join acs's master (decision 10).
    acs-pgn measured 51 ms to `ACS-READY` cold on loopback; on a real
    host that is several round trips plus authentication, and a hardware
    key wants a touch.
  - **RTT-adaptive buys nothing the floor does not.** The round trip is
    free to measure — a `PING`'s nonce is its own timestamp — but a few
    times it is well under a second on every path acs is used over
    (loopback, LAN, a continent, even a geostationary hop of ~600 ms), and
    the interval must still exceed the 3 s ping interval plus a round trip
    or a quiet link is dead before it is asked. So the floor would decide
    everywhere, and choosing it is choosing a fixed interval. Worse, the
    silence the interval has to ride out is not the round trip: a host
    stalled on swap or CPU, a master's `PING` behind 64 KiB of output on a
    slow uplink (the cap above), a bufferbloated link under upload — an idle-time
    RTT underestimates exactly those, which is where an adaptive interval
    would raise false alarms.
  - **The drops worth catching fast are caught already**: a wake or a
    Wi-Fi switch by netwatch in 2 s (acs-ft1, above), a host or `sshd` that
    went away cleanly by the closed connection. `ACS_DEAD_MS` stays the
    override for a reliable path where faster detection is wanted (the
    frozen-host check in [VERIFICATION.md](VERIFICATION.md) runs at 3 s).
  - **What would reopen it**: `-v` logs from real use showing drops that
    netwatch missed, that ran the full 10 s, and whose redial then
    succeeded at once — the one case this costs time in.
- **A network change during the handshake abandons it and dials again at
  once** (acs-xo1). So a change means something in each of the three
  phases a client can be in: **offline**, it cuts the wait short and
  redials (acs-6p8, above); **connected**, it asks the host and shortens
  the dead-link timeout (acs-ft1, above); and **handshaking** — from the
  dial until the `WELCOME` — it ends a dial that is very probably doomed,
  instead of leaving it to run out its timeout, 30 s on a redial
  (`ACS_REDIAL_TIMEOUT_MS`) and 120 s on the first connection
  (`ACS_DIAL_TIMEOUT_MS`). The laptop opened on another network
  while acs was mid-connect is the case: the connection ssh was making
  went with the old address the moment the lid opened.
  - **Both halves of the handshake, every dial that has a session behind
    it.** The dial watches the network while it waits for the marker —
    ssh's own handshake, authentication, the remote startup files, the
    prelude — and the serving loop while it waits for the `WELCOME`. That
    is the redial, the first connection of a named session, and the
    session menu's dial that plain `acs <host>` makes (§4.4): the first
    connection is the 120 s case and the one a user feels most, so it is
    treated the same. The fresh dial gets a whole timeout of its own; a
    joined master is ended with the dial, since its connection was made
    from the network that went. Side calls (`acs list`, the menu's ending
    of a session) do not watch: they are short and nobody is waiting on a
    session.
  - **Abandon, not shorten.** acs-ft1 brings a deadline forward because a
    connected link has a question it can ask — a `PING` costs one frame
    and answers in a round trip. A handshake has none: before the marker
    nothing is listening, and the dial's own remaining work (key exchange,
    authentication, startup files, an install) legitimately takes longer
    than any short deadline would allow, so shortening it would kill good
    dials and still wait on bad ones. Abandoning costs only the time the
    dial had already spent — nothing typed is lost, keys typed into a
    redial being dropped anyway (§5.2) — and the fresh dial is made from
    whatever network the machine is on now.
  - **What counts: a change that took a network away.** A dial was made
    from one of the networks the watcher holds; which one is ssh's
    business (a `ProxyCommand` or `ProxyJump` hides it entirely), so acs
    cannot ask whether *its* address went — but it can ask, for free,
    whether *any* did (`Change::removed`, the held set against the new
    one). A change that only added a network — a second interface, a
    phone tethering, a VPN coming up — left every address a dial could
    have been made from in place, and is let pass: dropped, not spent
    (acs-0n8), so the next hint offers it again, and once the `WELCOME`
    is in it is acs-ft1's question like any other. A change that removed
    one is acted on, even where the dial might have been on another
    interface that survived; that mistake costs one dial, the other one
    up to two minutes.
  - **Not while ssh is asking the user something.** Killing ssh at its
    password prompt would throw away what is being typed there, so a dial
    that holds the terminal for a prompt is left to finish, the change
    dropped rather than spent. On a redial with the command keys
    (acs-8ax, below) that is exact: from the hand-off on, the dial is
    ssh's to the end, as its stdin is. A dial that shares acs's cooked
    terminal — the first connection, a redial without a terminal to hand
    over — cannot see a hand-off, and judges by the terminal's echo, which
    ssh's password, passphrase and PIN prompts turn off while they read; a
    terminal acs cannot read the modes of counts as asking. The one prompt
    that keeps its echo, the host-key question on a first meeting, can be
    lost to a change on a dial that shares the terminal; the fresh dial
    asks it again. Past the marker ssh asks nothing, so the serving loop
    abandons without looking.
  - **The greeting goes with the dial** (acs-trw), and nothing of it is
    left behind: the `HELLO` written ahead of the marker went into the
    pipe of an ssh that is killed, and the fresh dial writes its own into
    a new one. The remote install (`ACS-NEED`) runs between two dials, so
    a change during it is read by the dial after the install — which then
    starts again, at worst, and finds acs installed; a change during the
    dial that asked for it restarts that dial, which asks again.
  - **No storm.** Each restart acts on the change, so the networks held
    move with it and the next hint about the same move is not a change;
    an interface that keeps coming and going costs one dial per time it
    goes. Under `-v` a restart says so: `the network moved under the dial
    — dialing again`, or `under the handshake` past the marker, and the
    timing lines show the phase as `network moved — dialing again`.
- Authentication prompts on reconnect (password, hardware key touch) are
  passed through, because ssh gets the controlling tty for prompts even with
  `-T`. With keys in an agent, reconnect is silent.
- **The command keys during a redial** (acs-8ax). A dial against a dead
  network can take its whole `ConnectTimeout`, and `Ctrl-] Ctrl-] d` used
  to do nothing until it gave up: the terminal was cooked for ssh, so the
  keys sat in its line buffer. They conflict with ssh's prompts — stdin is
  one terminal, and whoever reads first gets the bytes — so the redial is
  arbitrated by **job control** rather than by guessing whether ssh will
  ask for anything:
  - ssh is spawned in a **process group of its own**, in the background of
    the terminal, and the terminal is put in a mode that is cooked but for
    line buffering and signals (`ICANON`, `ISIG` and `IEXTEN` off), so acs
    reads each key as it arrives and feeds the command detector: `d`
    detaches at once, `x` says it needs the link as in the offline wait,
    the interrupt key ends the client as Ctrl-C did, and everything else
    is dropped. Keys echo, as they did in the cooked dial.
  - A background process that sets the terminal's modes or reads it is
    **stopped by the kernel** (`SIGTTOU`, `SIGTTIN`), and the signal goes
    to its whole process group — so a ProxyCommand's or ProxyJump's own
    ssh stops the transport too, which leaves those signals at their
    default. ssh's `readpassphrase` sets the modes
    (echo off, `TCSAFLUSH`) before it writes the prompt, for a password, a
    key passphrase, a PIN and the host-key question alike, and it is made
    to start over after the stop. acs looks for the stop every 50 ms
    (`waitid(WSTOPPED)`) and then **hands the terminal over**: the cooked
    settings back, ssh's group made the foreground (`tcsetpgrp`), the group
    continued. From then on stdin is ssh's and acs does not read it — the
    keys are not live for the rest of that dial, as no dial's were before.
    The prompt cannot have been seen before the hand-off, so nothing the
    user types at it can reach acs.
  - When the dial ends, however it ends, the terminal is taken back for
    acs's group and left cooked until the `WELCOME`, as a cooked dial
    leaves it (§5.2).
  - **The prompt runs without the program's input modes** (acs-9t7p). The
    hand-off restores the cooked termios, but the terminal's own modes are
    still the remote program's — zsh's bracketed paste among them, so a
    passphrase pasted at ssh's prompt arrived inside the paste markers and
    was refused. So before the hand-off acs writes, from what the mode
    observer has seen (§6.4), the defaults for every mode that changes
    what the keyboard and mouse send or hides what is typed: bracketed
    paste, mouse and focus reporting, the kitty keyboard flags (covered by
    a pushed legacy entry, so their values need not be known),
    modifyOtherKeys, application cursor keys and keypad, a hidden cursor,
    synchronized output. The program set them once and will not set them
    again, so a `WELCOME` that resumes it — `Resumed` or `Gap` — turns
    them back on, the kitty entry popped; a `Fresh` one resets and forgets
    them as before, and a leave in between undoes them with the rest. The
    **alternate screen and a scroll region stay**: leaving the one, or
    resetting the other (which homes the cursor), would move the prompt
    off the line the user is looking at, and neither comes back without
    the program repainting — the Ctrl-L redraw on reconnect cleans up the
    prompt's line where it is on. Attributes are not tracked, so they are
    not touched. A dial whose ssh never stops for the terminal writes
    nothing.
  - **Nor inside the program's open sequence** (acs-2m14). A link lost
    mid-CSI leaves the status line re-opening that CSI after it (§7,
    acs-p4u), and the first bytes of ssh's prompt would finish it — the
    `P` of `Password:` read as its final byte. The prompt is not the
    program's stream carrying on, so the hand-off ends the sequence and
    puts the observer's place in it aside; a `Resumed` `WELCOME` opens it
    again for the program's next byte, and a `Gap` or `Fresh` one forgets
    it, as it forgets a sequence the status line stepped over.
  - **Nor are acs's own lines** (acs-esyy). Every `acs:` note raised while
    ssh has the terminal — under `-v` the network watcher's trace
    (`network: … not a change`, `network changed`, `not acted on`) and the
    dial's phase lines (`ACS-READY seen`), otherwise the rare note about
    what the remote said — would land in the prompt's line, which then read
    `Password: acs: network: …`. They are **held**, oldest first, and
    written as the dial ends and the terminal is acs's again, ahead of the
    `WELCOME`. None is dropped: a `-v` trace is evidence, and the dial's
    timeout bounds how many can wait. What is written before the hand-off
    — `running ssh …`, `ssh spawned` — goes out as before.
  - **Nor on a dial that shares the terminal** (acs-vwny) — the first
    connection, a redial with no terminal to hand over. There is no
    hand-off to see, so the same hold follows the terminal's echo, as the
    network watcher's judgement does (acs-xo1, above): each time the dial
    wakes it looks, holds acs's lines while the echo is off and writes
    them as it comes back on, or as the dial ends. A slow first connection
    under `-v` still shows its phases as they happen; only the lines raised
    while ssh's password, passphrase or PIN prompt is up wait, and they
    are written once the answer is in, at the dial's next wake — at the
    latest its marker. A terminal acs cannot read the
    modes of holds nothing, and the host-key question, which keeps its
    echo, is not seen — a line can still land in that one.
  - **Which dials:** a redial (the first connection has no session to
    detach from, and keeps the cooked dial with ssh in acs's group) while
    acs has the terminal — in raw mode and the foreground of the terminal
    on its stdin. A client run in the background of its shell, or on a
    terminal that is not its controlling one, has no terminal to hand over
    and dials cooked, as before. A non-interactive key — agent, hardware
    touch, `SSH_ASKPASS` — never touches the terminal, so its redial is
    live from end to end; that is the common case the change is for.
  - **The hand-off is also what keeps a network change out** (acs-xo1,
    above): a redial that has handed ssh the terminal is not abandoned
    when the network moves, so a password half-typed is not thrown away.
  - What it does not need: no change to ssh's options. Interactive
    authentication on a redial still works exactly as it did, which is why
    this is not `BatchMode` on redials — that would have made a password
    host unable to reconnect at all.
- **The greeting goes out with the dial** (acs-trw): the `HELLO` is written
  into ssh's stdin as it is spawned, before the marker is awaited (§3), so a
  redial costs the ssh handshake and one trip for the `WELCOME` rather than
  two. `-v` names it as a phase of its own, `HELLO sent` (acs-ftn, §7), so
  that this is readable off one connection rather than measured with a
  harness. The size it carries is the terminal's as of the dial; a `SIGWINCH`
  while the handshake is in flight sends no `RESIZE` of its own — only a
  welcomed link does — so the client compares the size again on the
  `WELCOME` and sends one then if the window moved.
- **Before the first WELCOME there is a deadline too**: liveness only starts
  with WELCOME, and `ConnectTimeout` only covers the TCP connect and the
  banner, so a host that accepts and then says nothing would otherwise hold
  the client forever. **Through a proxy these deadlines are the only ones**
  (acs-7sti, fixed): OpenSSH applies `ConnectTimeout` to the banner
  exchange too, and behind a `ProxyJump` the banner waits on the jump
  host's login, so a password or passphrase asked there was cut off after
  10 s and acs dialled again; such a dial now goes without
  `ConnectTimeout` (§3, §12 decision 18).
  A connection has 30 s on a redial (`ACS_REDIAL_TIMEOUT_MS`) — then it is
  dropped and the client goes back to its backoff wait, where the command
  keys work even when ssh had the terminal — and 120 s on the first
  connection (`ACS_DIAL_TIMEOUT_MS`: time for a password or a key touch),
  then the client exits 255, each for the marker and again for the
  handshake. They are two knobs (acs-p46) because they are two things: one
  knob set both, so shortening the redial's to stop a hung redial holding
  the backoff up also shortened the window a first connection has for a
  human to answer it, and a 4:1 ratio kept between them would still have
  done so, only less. **A prompt on a redial gets its own window**
  (acs-u904, fixed): the redial's 30 s bounds a host that accepted and
  went quiet, not a person answering. It was counted from ssh's spawn even
  after the hand-off (§5.2), so a password, passphrase or 2FA code typed in
  more than 30 s was killed with ssh and the dial made again — while the
  network watcher already spared that same half-typed answer. From the
  hand-off the deadline is now two minutes on, the first connection's
  window (`ACS_DIAL_TIMEOUT_MS`), or the dial's own if that is later. It
  stays a deadline rather than none: a prompt nobody answers — or one ssh
  hangs at — still ends the dial and the client goes back to its backoff
  wait, the only way out of it that does not end acs (Ctrl-C at ssh's
  prompt does, as it would at a cooked one). A redial dialled cooked has
  no hand-off to see and keeps its 30 s. A
  takeover question restarts the handshake's clock, and a network change
  that took an address away ends the handshake at once and starts a fresh
  one with a whole timeout (acs-xo1, above).

**Persisting.** By default the client gives up where there is no session to
keep: no host of an alias answers at the start, the first connection fails,
or the link is lost before the first `WELCOME` — each exits 255. With
`--persist`, `persist: true` or `ACS_PERSIST=1`, a lost host is never given
up on; it is waited for with pings (`alias.rs`, the ping of §7.3) instead
of ssh dials:

- **The ping gate**: while the host is lost it is pinged every second for
  the first 30 s, then every `reachability_interval` (default 5 s, §7.2),
  and dialled only once it answers — at once, too, after a network change
  (netwatch), which also starts the fast pings over (acs-vxg). Most hosts
  that go away come back within seconds — a reboot, a VPN reconnecting — so
  the fast pings put the dial within a second of the host's return rather
  than up to a whole interval after it; a ping is one packet, and an outage
  that outlasts the 30 s costs no more of them than before. An interval
  below a second is used throughout. An alias is
  resolved again each time, so the first of its hosts to answer is the one
  dialled (§7.3); a plain host is pinged itself. A host that answers but
  whose ssh is not up yet gets a dial that fails and the gate again.
- **Everywhere a host is lost**: after a drop (replacing the 1 s → 30 s
  backoff for a host that can be pinged), and at the start — an alias none
  of whose hosts answers, a menu (§4.4) or first connection that cannot be
  dialled, a link lost before any session. Before a session exists the
  terminal is still cooked: acs says it is waiting once, shows the status
  line of §5.4 while it waits, and Ctrl-C gives up; after one, the command
  keys work as in the backoff wait (Ctrl-] Ctrl-] `d` detaches).
- **Hosts that drop pings** cannot be gated: an alias whose hosts all have
  `reachability_check: false` keeps the dial backoff while persisting.
- **Which setting**: `--persist` over everything, then `ACS_PERSIST` (`0`
  off, `1` on), then the `persist` of the alias's entry in use, the
  alias's, the global one (default off). Before any entry answered, the
  alias's decides. `--persist` and `--no-reconnect` contradict each other
  and together are a usage error.

**The timer knobs** (acs-r1k). Every deadline above, and the few elsewhere
that tests need to shorten, is an environment variable in milliseconds
(seconds where the name says so). They are internal — for tests, not in the
README's environment table — bar the ones marked README, which are listed
here only for how they interact with the rest. Each knob is read by the
process that keeps the deadline: the master's, set for the remote side, are
the remote environment's. `tests/knobs.rs` fails when a `*_MS` or `*_SECS`
name appears in `src/` and in neither this table nor the README's, so the
set stays visible; the cost of adding one is a row here.

| Knob | Default | What it bounds | Interactions |
| --- | --- | --- | --- |
| `ACS_PING_MS` | 3000 | silence before a `PING`, client and master alike | must stay well under `ACS_DEAD_MS`, or a quiet link is dead before it is asked |
| `ACS_DEAD_MS` | 10000 | silence before the link is dead (client redials; master drops its client) | ceiling for `ACS_NETCHECK_MS`, which only brings it forward; fixed, not scaled by the round trip (decision 12) |
| `ACS_NETCHECK_MS` | 2000 | time the host has to answer the `PING` a network change sends while up | only its own `PONG` clears it (acs-br2); time blocked writing to the terminal is not counted (acs-spd) |
| `ACS_BACKOFF_MS` | 1000 | the first wait of the redial backoff, after the free attempt | doubles to 30 s, or to itself if larger |
| `ACS_BACKOFF_RESET_MS` | 30000 | how long a link must serve, `WELCOME` to loss, for the backoff to start over | equal to `ACS_REDIAL_TIMEOUT_MS` by default; a redial spending that timeout never resets it (acs-omt2) |
| `ACS_PERSIST_FAST_MS` | 1000 | the ping gate's first pings after a loss, 30 of them, before it backs off to `reachability_interval` (acs-vxg) | never above `reachability_interval`; a network change starts the 30 over |
| `ACS_EARLY_MS` | 2000 | at most one network-change redial per interval in the offline wait | separate from `ACS_NETCHECK_MS`: this one guards a redial, that one a ping |
| `ACS_DIAL_TIMEOUT_MS` (README) | 120000 first connection, 30000 each host of `acs list` and the menu | a fresh connection's time to the marker, then to the `WELCOME` | not the redial's, which is its own knob (acs-p46); a network change that removed an address ends the dial at once and dials again with a fresh one, unless ssh is asking the user something (acs-xo1) |
| `ACS_REDIAL_TIMEOUT_MS` (README) | 30000 | a redial's time to the marker, then to the `WELCOME`, before it goes back to the backoff wait | shortening it leaves the first connection's `ACS_DIAL_TIMEOUT_MS` alone (acs-p46); the same network-change rule (acs-xo1) |
| `ACS_NOTE_HOLD_MS` | 500 | how long a diagnostic line waits for the output it would interrupt to reach a boundary, before it is written anyway | — |
| `ACS_MASTER_REBIND_MS` | 5000 | how often the master checks its socket path is still there (§4.2) | the backstop: a new master for the name prods the old one at once (acs-lbba) |
| `ACS_MASTER_HELLO_MS` | 10000 | time a new connection to the master has for its first whole message (acs-3anc) | the client's `HELLO` goes with the dial, so this is never a round trip short |
| `ACS_MASTER_ORPHAN_MS` | 30000 | how long a new master waits for a client to create its session | — |
| `ACS_PIPE_UNCLAIMED_MS` | 604800000 (7 days) | how long a command on pipes that has ended waits, with nobody attached, for its client to come back for the rest (§5.5, acs-f1sp) | restarts at every attach; never runs while the command is still producing output (decision 22) |
| `ACS_PRUNE_AFTER_SECS` | 2592000 (30 days) | how long an unused installed version is kept (§8) | — |
| `ACS_PRUNE_EVERY_SECS` | 86400 (1 day) | least time between prune runs | — |

Two more of the same shape are plain constants with no knob: `PENDING_MS`
(100, `keys.rs`), how long an incomplete escape sequence from the local
terminal is held before it is sent as typed — local stdin only, so no link
latency reaches it — and the master's `KILL_GRACE` (3 s), between `SIGHUP`
and `SIGKILL` on a kill. The README's user-facing timers
(`ACS_ESCAPE_TIMEOUT_MS`, `ACS_CONTROL_FALLBACK_MS`) are documented there.

### 5.4 Status while disconnected

Anything the client prints corrupts the screen the remote program drew, and a
lossless resume will not repaint it. So:

1. While the link is merely quiet (< 10 s, or < 2 s when this machine's
   network has just changed under it, §5.3), print nothing. A terminal that
   is not reading is not a quiet link in either case: bytes read count
   against the 10 s, and time blocked writing to the terminal does not
   count towards the 2 s (§5.3, acs-7k7, acs-spd).
2. Once declared dead, write one status line on the bottom row using
   save-cursor / restore-cursor, and set the window title with the xterm title
   stack (push `CSI 22;0 t`, pop `CSI 23;0 t`) so the remote's title comes
   back afterwards. The link died where it died, which may be inside a
   sequence the last frame opened, so the line is written **over** that
   sequence and not into it: ended with an `ST` before it and written again
   after it (§7, acs-p4u). The cursor, the title and the stream all come
   back. Each backoff step and each ping shows its status, but a line
   already up is drawn again only when what it would write differs — text,
   row or the sequence it steps over — or a note has been written since
   (acs-ysx).
3. After a successful resume that followed a printed status line, force one
   redraw to clean up the line: the client sends two RESIZE frames (one row
   fewer, then the real size), since an unchanged size raises no `SIGWINCH`.
   Full-screen programs repaint; a plain shell prompt may leave the line in
   scrollback, which is acceptable. The Ctrl-L every resume sends (§5.2,
   unless turned off) makes a shell clear and repaint too.
   Straight after the pop the title is also set again explicitly (acs-r3m):
   to the last `OSC 0` or `OSC 2` title the program set, which the mode
   observer (§6.4) remembers, or to a neutral `acs: <host>` if it never set
   one — after a fresh attach, the new program's, so none yet. Terminals
   that ignore the title stack (macOS Terminal.app among them) would
   otherwise keep the "connection lost" title for good; one that honours it
   is handed the same title it just popped. This happens on every WELCOME
   that follows a status line — resume, gap, or fresh attach.
4. Whatever ends the client — resume, detach, or the session ending while
   the link was down — pops the title and blanks the status row on the way
   out, so the terminal is left as it was. Leaving, the pop is not followed
   by an explicit title: the program's belongs to a session the terminal is
   leaving, and a neutral one would overwrite what a stack-aware terminal
   just restored. While offline, the command key
   uses the same key and window (`ACS_ESCAPE_TIMEOUT_MS`) as online — it is
   the same detector, which outlives both the wait and the link (§6.1), so a
   press held when a backoff expires into a redial is still held when the
   wait comes back.
5. **A title prefix** (`title_prefix`, §7.2, acs-1ncw), when one is set,
   goes in front of every window title the program sets, so a window says
   which host it is on. The mode observer (§6.4) stops right after the
   `ESC ] 0 ;` or `ESC ] 2 ;` that opens a title; the client writes the
   prefix there and the rest of the title follows as the program wrote it.
   Nothing is held back, so a title split across frames is prefixed all
   the same, and the bell and notes still wait for the first boundary.
   `OSC 1` (the icon name) is left alone. The observer remembers the
   program's title without the prefix, and the title set again after an
   outage (item 3) gets the prefix in force then, as do the outage title
   itself (`<prefix>acs: <host> — connection lost …`) and the neutral
   `acs: <host>`. Its placeholders are filled in again when the session
   becomes known (`{session}` is empty before the first WELCOME of `--new`)
   and after a redial chose another host. Nothing is prefixed on pipes
   (§5.5). A program that asks for the title with `CSI 21 t` gets it back
   with the prefix, which is the title the terminal holds. A program that
   never sets a title leaves the window's as it was: acs sets none at
   attach.

### 5.5 A command on pipes

`acs host -- cmd` without a terminal (§7.7) — `tar c dir | acs host -- tar
x`, `acs host -- cat log > here` — is a session whose program has **pipes
instead of a pty**: a stdin, a stdout and a stderr of its own, as sshd gives
a command without `-t` (acs-182f, decision 21). Everything else is a
session's: the one-shot numbered name (`--new`'s, §4.4) that ends with the
command, the master, the ring, the input sequence, liveness, redial and
resume (§5.2, §5.3). What is different is all on the far side of the frames
the session already has; there is one new flag and no new frame type.

```mermaid
sequenceDiagram
    participant C as client (stdin, stdout, stderr)
    participant M as master
    participant P as command (pipes)
    C->>M: HELLO(pipe, create)
    M->>P: $SHELL -c cmd, stdin/stdout/stderr on pipes
    C->>M: INPUT(0, bytes…) … INPUT(n, empty) = end of input after n
    P-->>M: stdout bytes / stderr bytes
    M-->>C: DATA(offset, [1 len bytes][2 len bytes]…)
    C->>M: ACK(offset written out)
    Note over C,M: link drops: the command runs on, its output kept in the ring
    C->>M: HELLO(pipe, resume offset) then unacked INPUT, the empty INPUT again
    M-->>C: WELCOME(resumed), DATA from that offset
    P-->>M: exits, both outputs at end of file
    M-->>C: EXIT(status), once all output is sent
    C->>M: DETACH (the EXIT arrived) — the master ends
```

- **HELLO** carries `pipe`, a trailing byte written only when set, so every
  other HELLO is byte for byte what it was. The master runs the command on
  pipes when it creates the session, and **refuses a HELLO whose `pipe`
  differs from the session's** (`BAD_REQUEST`, "runs without a terminal
  and cannot be attached"): a terminal attached to a stream of records
  would show the records, and a pipe client attached to a pty would get a
  screen. The session menu still lists a piped command whose client is
  between links, as it lists any session nobody is attached to; choosing it
  says the above (marking it there is acs-km7x).
- **The master** creates three pipes, closes-on-exec its own ends, and
  starts the command as it starts any (§4.2): `$SHELL -c`, `setsid`, the
  same environment — without `TIOCSCTTY`, since there is no terminal. Its
  stdin's write end stands where the pty was, so the input queue, its
  high-water mark and the `ACK`s that count what the program has taken
  (§5.2) are the pty's code unchanged. Resizes have nothing to resize and
  fail harmlessly; a kill signals the command's process group, as it does
  without a foreground group.
- **One ring, one offset, both streams.** Each read from stdout or stderr is
  one **record** in the ring: a tag (`1` stdout, `2` stderr), its length as
  a `u16` BE, its bytes. DATA, resume and `WELCOME`'s offset are the
  session's unchanged — offsets count ring bytes, records and all — and the
  client splits the records back out to its own stdout and stderr, keeping
  across DATA frames, and across links, the record it is in the middle of. A
  tag other than 1 or 2 is a protocol error: nothing but the two streams is
  ever written. Chosen over a DATA per stream with a ring and an offset each
  (decision 21): that is a second ring, a second resume offset in HELLO and
  WELCOME, and a second backpressure rule, for the one thing records give up
  — a chatty stderr takes ring room from stdout, which backpressure makes a
  matter of speed, not of loss. Records also keep the order the master read
  the two streams in, which per-stream offsets would not.
- **Output is kept until it is written out.** A pty session lets the ring
  wrap while nobody is attached (§4.2) and repaints over a gap; a pipe has
  no screen to repaint. So on pipes the client **ACKs output** — `ACK`
  c→m, the offset it has written to its stdout and stderr, once per pass of
  its loop that wrote any — and the master never overwrites past the last
  ACK, attached or not, reading the command's output only while the ring
  has room for a record (more than its 3-byte header). A resume's offset
  counts as an ACK. The command therefore blocks on a full pipe while the
  link is down, as it would on a slow reader, and loses nothing. A resume
  that is not lossless (`gap`, or `fresh` into a session it did not create)
  cannot happen to an honest master, and the client ends with "the
  command's output was lost" rather than write past the hole. Throughput is
  bounded by the ring per round trip (1 MiB by default, `ACS_RING`).
- **End of input is an empty INPUT** at the sequence where stdin ended — a
  frame a pty session never sends, since a terminal has no end of file to
  pass and an INPUT with no bytes encodes to nothing (`encode_input`). The
  master records it and closes the command's stdin once every byte before it
  has been written, so the end comes in its place, after all the input. The
  client sends it when stdin reaches end of file (at once for `-n`), and
  again after every `WELCOME`, behind the unacked bytes it resends; the
  master closes stdin once, and an empty INPUT after that changes nothing,
  so a link lost on either side of it neither loses the end nor delivers it
  twice. It needs no acknowledgement of its own: the input sequence places
  it, and resending is free.
- **Input the master did not acknowledge** is resent on resume and written
  once (§5.2): the client keeps every byte until an `ACK` says the
  command's stdin took it, and stops reading stdin while 1 MiB is unacked or
  queued for the link, so a fast `tar c` waits for a slow link rather than
  filling memory. A command that closes its stdin early reads no more: what
  it was sent is discarded and acknowledged — what ssh does with input for
  a closed channel — rather than queued for ever.
- **EXIT waits for both streams.** The command's end is its exit status and
  end of file on both stdout and stderr, as sshd waits for: a background job
  that keeps stdout open keeps the session, as it keeps an ssh channel. Then
  the master sends `EXIT` to an attached client once all output has been
  sent to it — so it arrives behind the last DATA — and **waits for that
  client's `DETACH`**, which says the EXIT arrived, before it unlinks its
  socket and ends. A link lost before it gets the DETACH is resumed like any
  other, and the resume is sent what was left and the EXIT again. While it
  waits it is listed in `acs <host>`'s menu as *piped* rather than
  *detached*, is not offered for attaching, and can be ended there (§4.4,
  acs-km7x).
- **A client that never comes back** — killed with `SIGKILL`, its machine
  gone — is waited for **a week** (`ACS_PIPE_UNCLAIMED_MS`, 604800000), and
  then the master ends as at the DETACH (acs-f1sp, decision 22). The clock
  runs only while **nobody is attached and the command has ended** (its
  status and end of file on both streams): an attached client, even one
  that has its EXIT and has not said DETACH, holds it back, and a command
  still producing output — blocked on a ring full of what nobody has
  acknowledged — has not ended, so it is never given up on; it is a
  running session, like a detached one. Every attach restarts the clock.
  What is lost is only what a client back after the week would have
  collected: the rest of the output in the ring and the exit status. A
  week is chosen because a living client never stops redialling once it
  has a session (§5.3, the backoff tops out at 30 s; `persist` pings every
  `reachability_interval`), so the only clients the bound can strand are
  ones that were away — a laptop asleep overnight or over a weekend, a
  client stopped with Ctrl-Z — and a week outlasts those with room, while
  what it holds is one process and one ring (1 MiB by default). Such a
  client, back, resumes by its session's instance and finds no session:
  the proxy, or a later session that took the freed number, answers
  `NO_SESSION` — a piped resume of another instance is never attached, nor
  allowed to take a session over — and acs says *the command's session has
  ended: its exit status and any output not written here are lost*, and
  exits 4, the no-session status (§7).
- **Ending it early.** `SIGINT`, `SIGTERM` or `SIGHUP` to the client — Ctrl-C
  on `acs host -- tail -f log | grep x` — sends `KILL` (§4.2) and waits for
  the EXIT, so acs leaves with the command's status (129, its `SIGHUP`)
  rather than leaving it running for a client that is not coming back. The
  same Ctrl-C usually kills the link's ssh too, which shares the terminal's
  process group, so the request is kept and sent again by the next link;
  while no link is up a second signal gives up waiting, leaving the session
  running. A stdout that no longer takes writes (`| head`) sends `KILL` and
  leaves at once. A session asked to end stops on pipes as on a pty: with
  the child, without waiting for a DETACH.
- **Nothing of acs's on the streams.** No status line (§5.4), no Ctrl-L
  (§5.2), no raw mode; the offline wait reads no stdin, which is the
  command's input, and no command keys. Notes still go to stderr as for a
  session, which `-v` makes many of.
- **Versions.** The client always runs the remote acs of its own version
  (§8), so its proxy and any master its proxy starts speak its protocol; a
  piped command's session is always created by that master, and a resume
  only ever reaches it. A master of another version never sees a pipe HELLO
  — and if it did, would refuse it as a malformed frame, not misread it.
  Its `STATUS_REPLY` carries the same trailing `pipe` byte (acs-km7x); an
  older acs listing the host fails to decode that one reply and leaves the
  session out of its list, as it does any socket that answers oddly, rather
  than offering it. No frame changed for any other session, so
  `PROTO_VERSION` stays 1.

## 6. Command mode

### 6.1 Behaviour

| Keys | Effect |
| --- | --- |
| Ctrl-] | Held for up to **400 ms**. If nothing else arrives, it is sent to the remote. |
| Ctrl-] then any other key within 400 ms | Both keys sent to the remote, in order, immediately. |
| Ctrl-] Ctrl-] within 400 ms | Enter command mode: the next key is a command. The terminal bell rings. |
| … then `d` | **Detach.** `DETACH` to the master, restore the local terminal, exit 0. The session keeps running. Works even while the link is down (it is purely local then), in a redial too unless ssh is prompting (below). |
| … then `x` | **Exit.** `KILL` to the master, wait for `EXIT`, restore the terminal, exit with the child's status. Needs the link; if it is down the client says so and stays in the session. |
| … then any other key, or nothing for **2 s** (longer if the escape window is, below) | All the held keys are sent to the remote as typed. |

Holding the key is not a double tap: kitty auto-repeat events (`:2`) are
ignored, and after a double tap further legacy repeated bytes are forwarded
without arming again until a gap of the escape window passes between presses
(acs-jo3k).

The only cost is that a lone Ctrl-] reaches the remote up to 400 ms late. The
window is a setting (`ACS_ESCAPE_TIMEOUT_MS`), and so is the key.

**One window setting, covering both halves of the gesture.** The gesture has
two clocks — the gap allowed *between* the presses, and the time to then
*choose* a command key — and `ACS_ESCAPE_TIMEOUT_MS` sets both. Precisely:
it is the gap between the presses outright, and the window to choose is that
value or **2 s**, whichever is longer.

Until acs-mq0 the second window was a bare 2 s constant with no knob at all,
which got the person most likely to set the variable exactly backwards:
someone who widens it because 400 ms is too quick for them has said "I am
slower than the default", and acs answered by relaxing the half of the
gesture they had not complained about while leaving the other half as it
was. Two settings would be more precise — the double tap could stay crisp
while the choice was relaxed — but that is a distinction nobody has asked
for, it costs a seventh timer knob (acs-r1k), and "give me longer" is one
thought, so it is one setting.

The floor is what keeps the single setting honest in the other direction. A
*tighter* window, `ACS_ESCAPE_TIMEOUT_MS=150` for a user whose Ctrl-] is
busy in vim, says the double tap should be crisp; it says nothing about how
fast they can pick `d`, and taking the choice down to 150 ms with it would
be a worse bug than the one this fixes. So the setting widens both windows
and narrows only the first.

This widens the meaning of an existing variable, which is a behaviour change
for anyone already setting it — a small one, since the default is unchanged
either way (400 ms and 2 s), and in the direction they asked for.

**The detector's lifetime.** There is **one** detector, and it lives as long
as the client does — not as long as a link, and not as long as one wait
between redials. It belongs to the local terminal, whose byte stream never
reconnects. A Ctrl-] held when the link dies, when a backoff expires into a
redial attempt, or when the session comes back is therefore still the first
press of the double tap on the other side, and **the escape window is the
only thing that ends a half-finished gesture**.

Until acs-e80 it was not: the offline wait (§5.4) built a fresh detector on
every entry and the online loop one per link, so a press that straddled
either boundary was dropped without a trace — invisible at the default
400 ms, where a boundary almost never falls inside the window, and reachable
as soon as someone widened `ACS_ESCAPE_TIMEOUT_MS` past their backoff
because 400 ms was too quick for them.

Clearing the detector at a link boundary would put a second, invisible
expiry on the window the user configured, and it picks the worse of the two
failures. A press silently dropped mid-gesture means the command key that
follows lands in the program instead — `Ctrl-] Ctrl-] d` types a `d` at the
shell. The failure in the other direction, a stale press arming command mode
much later, cannot happen: `Held` and `Command` expire on their own clocks
whatever the link is doing.

One consequence is deliberate. A lone press held while the link was down and
released after it came back **is** sent to the program, where a key typed
into a dead link is dropped (§5.2). The escape key is not typed at the
program: the client consumes it and only releases it once it turns out not
to be a command. What §5.2 drops is input the user aimed at a program that
could not receive it; what this forwards is one escape press, no older than
the escape window, released into a live link exactly as the online path
would have released it.

"Came back" means the `WELCOME`, not the dial. A press whose window runs out
while a redial is still in its handshake was typed into that dial, and is
dropped like any key typed into one (§5.2) — it is not sent as `INPUT`
ahead of the `WELCOME` (acs-wnhd). Which side of the `WELCOME` the window
ends on is a matter of milliseconds, so either outcome is acceptable; what
is not is a byte reaching the program from a link that was not yet up.

**When the keys are live.** Always while a link is up, always in the wait
between redials (§5.4), and during a redial until ssh asks for the
terminal (acs-8ax, §5.3): once it has, the keys are ssh's — a password
must reach ssh and nothing else — until that dial ends, and the next wait
honours them again. The first connection's dial, which has no session to
detach from, and a client that is not in the foreground of its terminal
dial with the keys off. The detector carries through all of these, a
redial included: a press held when the dial starts is still held in it.

Command mode prints nothing on the screen — it only rings the bell (below):
the local terminal shows only what the remote sent. The table is intended to
grow — `r` (force redraw) and `?` (help, followed by a redraw) are obvious
next entries — but only `d` and `x` are in scope.

**The bell.** Entering command mode rings the terminal bell (`BEL`, `0x07`),
so the user knows the next key is a command. It is on by default;
`command_bell: false` (§7.2) turns it off, and `ACS_COMMAND_BELL` overrides
the file (`0` off, `1` on). The bell does not break the transparent stream:

- The client writes it to the **local terminal**, as it writes the status
  line (§5.4). Nothing is added to the program's input, and the output bytes
  are unchanged — the bell goes between them.
- It goes only at a **boundary** of the output: not inside an escape
  sequence, not inside a UTF-8 character, and above all not inside an
  OSC/DCS/APC/PM/SOS string, which a `BEL` would end early (an unfinished
  title or OSC 52 copy would be cut short). The mode observer (§6.4) already
  lexes the output and knows where it is. If the output is inside such a
  sequence, the bell waits and is written as soon as the output reaches a
  boundary — right after the ST or `BEL` that ends the string. It is dropped
  if command mode ends first (a key, or the window to choose running out),
  so a late bell never announces a command mode that is over. An `acs:` note
  printed under `-v` waits for the same boundary and is written at the same
  point (§7), with
  the difference that it is never dropped: an announcement nobody needs any
  more is noise, a diagnostic that never arrives is a bug.
- It rings only when command mode arms and then waits: Ctrl-] Ctrl-] and the
  command key arriving in one read (a paste without bracketed paste, or
  typed faster than the terminal is read) need no announcement. Inside a
  bracketed paste the escape key is never recognised (§6.3), so it never
  rings there.
- The same holds while the link is down (§5.4), where the offline wait arms
  command mode with that same detector — literally the same one, as above.

### 6.2 Is Ctrl-] a good choice?

Ctrl-] is byte `0x1D`. Who uses it:

| Program | Use | Double-tap within 400 ms plausible? |
| --- | --- | --- |
| vim / neovim | jump to tag (`:help` links, ctags, LSP go-to-definition) | Rare. Two jumps in a row is possible but not fast |
| emacs | `abort-recursive-edit` | Rare |
| telnet | escape character | Only if you run telnet inside the session |
| bash / zsh line editors | jump to next occurrence of a character (readline `character-search`, zsh `vi-find-next-char`) | No — rarely used, and a double tap only searches for `^]` |
| Claude Code, less, htop, git TUIs | nothing | No |

The alternatives are worse. **Ctrl-\\** (dtach's default) is SIGQUIT in every
shell. **Ctrl-^** is vim's alternate-buffer switch, which people double-tap
constantly. **Ctrl-_** is undo in readline and emacs. **Ctrl-]** is the
traditional escape for remote-terminal tools (telnet, `virsh console`), and
the double tap makes a clash with vim's tag jump very unlikely.
**Recommendation: keep Ctrl-] Ctrl-]**, configurable.

### 6.3 Recognising the key — three encodings

Modern TUIs change how the local terminal encodes Ctrl-]. The detector must
match all of these, or command mode silently breaks inside exactly the
programs this tool exists for:

| Mode (turned on by the remote program) | Bytes for Ctrl-] |
| --- | --- |
| legacy | `1D` |
| kitty keyboard protocol (`CSI > flags u`) | `CSI 93 ; 5 u`; with event types `CSI 93 ; 5 : 1 u` (press), `: 2` repeat, `: 3` release |
| xterm `modifyOtherKeys` level 2 | `CSI 27 ; 5 ; 93 ~` |

Rules:

- The detector sits on the **input** path and consumes whole escape sequences,
  so it never matches inside a longer sequence, and a sequence split across two
  `read()`s is buffered until complete.
- A release event for a held or consumed Ctrl-] goes where its press went
  (forwarded together, or swallowed together), so the remote never sees an
  unmatched release.
- **Bracketed paste** (`CSI 200 ~` … `CSI 201 ~`) is forwarded untouched: a
  pasted `0x1D 0x1D d` must not detach you.
- Terminal replies to remote queries (DA, OSC 11, `CSI ? u`, XTVERSION) start
  with `ESC`, never with a held key, so they are never delayed. They, mouse
  reports and focus events are forwarded at once and do not break a pending
  double tap. Inside a reply's string — OSC, DCS or APC (kitty graphics),
  the only ones terminals send — the escape key is not looked for until
  `BEL` or ST, until 100 ms pass without a byte, or after 64 KiB: a Meta key
  sends the same two bytes (Alt+_ is `ESC _`), and without the timeout it
  would leave command mode deaf until the next `BEL`. `ESC ^` and `ESC X`
  (PM, SOS) are keys. The byte cap covers what the timeout cannot (acs-55v):
  the timeout only fires once the bytes *stop*, so a remote that keeps them
  coming — a multi-megabyte clipboard set with OSC 52 and read back in a
  loop — would otherwise hold the detector inside the string for as long as
  it liked, sending `Ctrl-] Ctrl-] d` to the attacker instead of detaching
  and leaving no way out but killing the terminal.
- One exception to reassembly: a read that ends in a **lone `ESC`** is the Esc
  key and is sent at once — vim users press it constantly, and delaying it is
  worse than missing the rare escape-key sequence split right after its first
  byte. An incomplete `CSI` at the end of a read is held for at most 100 ms.

### 6.4 Restoring the local terminal on detach

The remote program may have turned on terminal modes that should not outlast
the session: mouse reporting, bracketed paste, alternate screen, hidden cursor,
the kitty keyboard stack, `modifyOtherKeys`, focus events. dtach leaves them on,
which is why moving the mouse after a dropped `dsh` prints garbage.

The client runs a **passive observer** over the output stream: it scans for
the few mode-setting sequences above and records what is on. It never modifies,
delays or reorders the stream. On detach, exit, or an abandoned reconnect, the
client writes the matching resets (for example `CSI ? 1000 l`, `CSI ? 1049 l`,
`CSI < u`) and restores the original `termios`. On a successful resume it does
nothing, because the terminal state is still correct — unless the redial
handed ssh the terminal for a prompt, for which the input modes were turned
off; those it turns back on (acs-9t7p, §5.2). A resume after a **gap**
clears the screen but keeps the recorded modes: the program is the same one,
still in them, so a later detach still resets them. A **fresh** attach to
another program (the session was restarted) writes the old program's resets
before clearing the screen and forgetting them.

The observer also knows *where in a sequence* the stream is: between them
(the boundary a bell or an `acs:` note waits for, §6.1, §7), and, for a write
that cannot wait, which bytes end the open sequence and which write it again
(§7, acs-p4u).

## 7. Client

- Argument parsing matches `dsh`: `acs [ssh options] [user@]<host> [session]
  [--new] [--no-reconnect] [-- command…]` (§4.4, §7.1). `-r` is accepted and
  ignored, since reconnecting is the default. A command with no session
  named is `ssh host command`'s form, with ssh's `-t`, `-T` and `-n`
  (§7.7).
- **Listing is a command**: `acs list [ssh options] [-v] [[user@]<host>]`
  lists one host's sessions, or without a host every alias's (§7.3). `list`
  is a reserved first argument, as `config` and `upgrade` are (§7.4), and
  the ssh options come after it. `dsh`'s `-l`/`--list` are gone: either is
  a usage error pointing to `acs list` (decision 9).
- `cfmakeraw`-equivalent `termios` (dtach's flags), restored on every exit
  path: normal, signal (`SIGHUP`, `SIGTERM`, `SIGINT` before raw mode), and
  panic (`panic = "abort"` plus a restore in a drop guard and a signal handler).
- `SIGWINCH` → `RESIZE`, once a link is welcomed; one that lands while the
  handshake is in flight is caught up on the `WELCOME` (§5.3).
- Single-threaded `poll` loop over stdin, the ssh child's pipes, a self-pipe for
  signals, and a timer (escape timeout, pings) — the same shape as dtach.
- Exit status: the child's status after `EXIT` (128+n for signals), 0 on detach,
  and distinct codes for "host unreachable", "remote install failed" and
  "taken over".
- **`acs:` notes go where the bell goes** (acs-z22, §6.1). A note is written
  to fd 2 and the session's bytes to fd 1, and under `-v` both land on the
  same terminal with nothing in the stream to separate them. A note raised
  while the program is halfway through an escape sequence, an OSC string or
  a UTF-8 character therefore used to be written *into* it: the sequence
  split, or the note's own text swallowed as the body of a title. That is at
  its worst under `-v`, which is what someone reaches for when something is
  already wrong — the corruption arrives exactly where it looks like the bug
  being investigated. So, while the frame loop is relaying, a note raised
  with the stream mid-sequence waits for the first **boundary** the mode
  observer (§6.4) reaches and is written there, spliced between the two
  halves of the frame that gets to it exactly as the bell is. The
  boundary is the stream's and not the frame's: a sequence is split across
  two frames precisely because the host framed it that way, so waiting for a
  frame that happens to *end* at a boundary would leave the note behind
  steady output for as long as the output lasts.
  - **Never reordered, never dropped.** Held notes queue oldest first and are
    written in that order, ahead of anything raised after the boundary.
  - **Nothing outside the frame loop waits.** The dial, the offline wait and
    alias resolution have no frame in flight, and inside the loop a note
    raised at a boundary — which is where the stream is between frames, and
    always before the first one — is written at once. A note about a dial
    that is still hanging is worth nothing once the dial has finished.
  - **A quiet session cannot swallow one.** A program that stops
    mid-sequence, or a link that dies there, would hold a note for ever:
    the wait ends after `ACS_NOTE_HOLD_MS` (500 ms) or when the frame loop
    does, whichever comes first, and the note is then written *over* the
    open sequence, as the status line is (next bullet). Late beats lost.
  - **Outside the frame loop a note still knows the stream** (acs-ysx). The
    terminal stays wherever the last frame left it, and the status line
    puts it back inside the program's CSI on every step of an outage, so a
    note raised by the dial, the offline wait or alias resolution may well
    be written mid-sequence. Every note goes through one entry point that
    knows where the stream stands — told after every frame and whenever the
    observer is cleared or resynced — and steps over an open sequence the
    way the status line does. A debug assertion in the status line's own
    write checks that knowledge against the observer.
  - The status line (§5.4) and the other writes acs makes to fd 1 cannot
    wait for a boundary at all, and step out of the sequence and back in
    instead — next bullet.
- **acs's own writes step out of the program's sequence and back into it**
  (acs-p4u, §5.4, §6.4). A note can wait, and waiting is the whole of the
  rule above. The status line cannot: it goes up **because** a link was
  lost, it exists to explain a terminal that has just stopped responding,
  and the boundary it would wait for may never come — the decoder delivers
  whole frames, so the frame the drop cut in half is discarded and the last
  one delivered may well end mid-CSI or mid-OSC. Written straight out, the
  explanation the frozen terminal is owed is itself what corrupts it.

  So these writes are made **over** the stream rather than into it: an `ST`
  (`ESC \`) ends whatever is open before them, and where acs can do it
  faithfully the sequence is written again afterwards, byte for byte, so the
  program's next byte still means what the program meant by it. The mode
  observer (§6.4) already knows which sequence is open and has its bytes.

  - **A CSI, a bare `ESC` and a half-read character are handed back.** None
    of them has done anything to the terminal yet — a CSI acts on its final
    byte — so writing the parameters again is exact. A colour split across
    the drop (`ESC [ 1;31` … `m`) still arrives as one colour, minutes and
    a reconnect later. C0 controls the terminal already executed inside the
    CSI are not repeated, and a CSI longer than the 64 parameter bytes the
    observer keeps is not handed back, because its bytes are no longer all
    known.
  - **A string is ended and not handed back.** The body of an OSC, DCS, APC,
    PM or SOS may already have had its effect — a DCS is passed through as
    it arrives, and ending one dispatches what there is of it — so writing
    it again would do it twice, which is worse than the junk. **This is the
    cost that was chosen:** the rest of the program's string arrives on the
    resume and is printed as text. What ending it buys is that acs's own
    line is readable at all, and that is not hypothetical — a terminal that
    reads `ESC` as part of the string (which is how acs's own observer reads
    it) swallowed the title push, acs's title and the whole status line as
    the body of the program's title.
  - **The three writes are not treated alike, because their streams are
    not.** The status line and its clearing hand the sequence back: a
    `Resumed` attach carries the stream on from exactly where it stopped.
    The resets `leave` writes do not: acs is going, nothing more of that
    stream will ever arrive, and a terminal left inside a CSI would eat the
    first bytes of whatever runs next — including acs's own parting `acs:`
    note, which is raised after the frame loop and so is not covered by the
    hold above. Neither does the clear a `Fresh` or `Gap` attach writes:
    another program is talking now, or the same one across a gap whose next
    byte may start anywhere (§6.4). Those three end the sequence and stop
    there; the end is written even when there is no reset and no clear,
    since the status line may have put the terminal back inside it.
  - **The save/restore around the line does not help with this.** `ESC 7` /
    `ESC 8` bring back the cursor, the SGR attributes, the character set,
    origin mode and the wrap flag, and the xterm title stack brings back the
    title — which is why the line leaves no trace of *what it drew*. Neither
    of them is a parser state: the sequence the line is written inside of is
    outside everything they save.
  - **One write cannot ask the observer**: the emergency restore in the
    signal handler (a Ctrl-C while ssh redials, §7). It is async-signal-safe
    and writes static bytes, so it opens with an unconditional `ST` — an
    `ST` with no string open is ignored — and, being a way out, hands
    nothing back.
- **Connect timings** under `-v` (acs-pgn, `timing.rs`): one line per phase
  of a connection, `acs: timing: <connection>: <phase> +<step> ms (<total>
  ms total)`, for the first connection and for every redial. A phase a
  connection does not go through is not told, and nothing is told after the
  first output byte. They exist to show what dominates connect latency on a
  real host — the ssh handshake, remote startup files or the reachability
  deadline — before any of it is optimised. The phases, in order — this
  list is `timing::Phase`, and `tests/timing.rs` fails when the two differ
  (acs-fb7r):
  - `alias resolved` — an alias's pings and lookups.
  - `network moved — dialing again` — a dial or handshake abandoned for a
    network change (§7), told before the dial made again.
  - `shared ssh master checked` — acs's own master may be joined
    (acs-9n3, §7.1); not told where it may not.
  - `knocked` — the host was knocked before a dial that opens a
    connection of its own, or a knock under 2 s old reused
    ([KNOCK_DESIGN.md](KNOCK_DESIGN.md) §7); not told where there is no
    knock.
  - `ssh spawned`.
  - `HELLO partly sent` — the transport's pipe took only part of the
    greeting (below).
  - `HELLO sent` — the whole greeting has gone (below).
  - `ACS-READY seen` — the remote runs this acs.
  - `ACS-NEED seen` — instead of `ACS-READY seen`: the remote has no acs,
    or not this one.
  - `acs installed` — after `ACS-NEED seen`, the install on the same
    connection done (acs-6k2, §8.1).
  - `session list received` — the menu's `_proxy --pick` answered (§4.4).
  - `WELCOME received`.
  - `first output byte`.
- **`HELLO sent` is where the *whole* greeting has gone** (acs-ftn), so the
  order of the lines is what says whether the greeting overlapped the
  marker's leg (§5.3, acs-trw) or waited behind it — which is the one thing
  the reader cannot otherwise tell, and it is why the phase is not "the
  first byte went". On a connection that greets with its dial it therefore
  lands between `ssh spawned` and `ACS-READY seen`, `+0 ms`, and the win is
  read off the short `ACS-READY seen` → `WELCOME received` step after it.
  Two cases put it later, and neither is silent: the menu's connection owes
  its HELLO until after `session list received` (§4.4), and a greeting the
  transport's stdin pipe would not take in one write leaves the rest in
  `Link::pending` — told as `HELLO partly sent` at the dial, with `HELLO
  sent` only where `serve` writes the last of it. One phase would have to
  mean one of those two moments and mislead about the other.

### 7.1 ssh options

A handful of ssh's own options are accepted with ssh's spelling and meaning,
and passed **verbatim** to every ssh call `acs` makes — the session transport,
reconnects, `acs list` and remote install — so a host reachable as
`ssh -i ~/.ssh/id_work -p 2222 me@box` is reachable as
`acs -i ~/.ssh/id_work -p 2222 me@box`. `-L` is the one exception, and goes
to the session's ssh alone:

| Option | Meaning (as in ssh) |
| --- | --- |
| `-i <identity_file>` | private key to use; repeatable, ssh tries them in order |
| `-p <port>` | port |
| `-J <destination>` | jump host(s) |
| `-F <configfile>` | alternative ssh config file |
| `-o <option=value>` | any ssh config option; repeatable (e.g. `-o IdentitiesOnly=yes` to use **only** the `-i` key rather than the agent's keys first) |
| `-L [bind_address:]port:host:hostport` | forward a local port; repeatable — but on the session's connection only, see below. `-L none` drops what the configuration forwards |
| `[user@]host` | login name in the destination, as with ssh |

- **No `-l`**: ssh's `-l <login>` is not accepted (and `dsh`'s `-l`, its
  `--list`, is now `acs list`). The login name goes in `user@host` or
  `-o User=<login>`.
- `acs` does not interpret these values (a `~` in `-i` is expanded by ssh, as
  usual). `ACS_SSH` or `--ssh <path>` picks the ssh binary; default is `ssh`
  on `PATH`.
- **A key from the configuration**: an alias or one of its entries may name
  an `identity_file` (§7.2, §7.3), which `acs` passes as `-i` after the
  user's options — but only when those name no key, neither `-i` nor
  `-o IdentityFile` (any case, `=` or space): a key on the command line
  replaces the configured one rather than being tried alongside it.
- **Precedence**: ssh keeps the *first* value it sees for an option, so `acs`
  places the options its transport depends on (§3: `-T`, `-e none`,
  `ServerAliveInterval=0`, and the control options below) **before** the
  user's. A stray `-o ControlMaster=auto` cannot break reconnects; every
  other option, including all `-i` keys, applies as given.

**The ssh master acs owns.** A full handshake is six to eight round trips
plus, on a hardware key, a touch — and until acs-9n3 it was paid again on
every `acs <host>`, detach-and-reattach included, and again on every
`acs list <host>`. OpenSSH can skip all of it by opening another channel on
a connection that is already up. acs therefore keeps **its own** master:
never the user's `ControlPath`, and never on a connection acs did not open.

- **Which calls use it.** The session's **first** connection (the menu's
  connection is that same one, §4.4) and **side** calls. A **redial** never
  does, and `acs list` over every alias (a *batch* call) **joins but never
  starts** one: it asks a dozen hosts at once, so a master per host would
  leave a dozen authenticated connections behind a listing, and several
  `ControlMaster=auto` racing for one host wedge each other.
- **A batch only joins** (acs-hmv, `mux::join`). Once an alias is
  resolved, the batch call for it is given acs's socket only if a master
  answers on it now — the socket file is there and `ssh -O check`
  succeeds — and then asks with `ControlMaster=no` and that `ControlPath`,
  no `ControlPersist`: it uses the master and can create none, so there is
  no race. Every other host keeps the plain batch call, the user's own
  multiplexing included. The questions this settles:
  - *The cost where there is no master* — most hosts in a listing: a
    `stat`; the check is not even run without a socket file. Where it does
    run it is a local round trip to the master (a few ms), against a
    handshake saved.
  - *Why check at all*, rather than set the path and let ssh fall back:
    with `ControlMaster=no`, OpenSSH dials on its own when the socket is
    missing (silently) **and** when it is stale — but on a stale one, left
    by a master that was killed, it first prints `Control socket
    connect(…): Connection refused` on the terminal the table or the menu
    is drawn on, and it does not unlink the file. The check keeps that line
    off the screen, and keeps a host with no live master on exactly the
    call it had before.
  - *A half-dead master* — the socket answers, the connection under it is
    gone: the batch is a dial that joins a master, so it gets
    `ACS_CONTROL_FALLBACK_MS` like any other (next bullet); the master is
    ended and the host asked again on a connection of its own, within the
    same answer limit. One host's line waits 2 s; the others are not held.
  - *The interactive session sharing the master.* One alias is one host,
    so a listing opens **one** channel per master (two aliases naming the
    same host, two) — what `acs list <host>` has done on the same master
    since acs-9n3 — carrying a few kilobytes and closing. ssh multiplexes
    channels with their own windows, so a session's stream is not queued
    behind it. A listing never ends a master that answered: only the
    fallback above does. Measured over real ssh (`e2e_17`, a container on
    loopback) with a session streaming on the master through ten listings:
    its stream stayed consecutive, the master's pid was unchanged, and a
    listing took 33 ms (median of 5) on the master against 50 ms on its
    own connection — on loopback, where a handshake costs almost no round
    trips; on a real link each host saved is the handshake's round trips
    and any key touch.
  - *A per-host opt-out* is not needed: a batch only joins a master a
    session or side call already started, so whatever keeps a host from
    having one (a forward, `ACS_CONTROL_PERSIST=0`, a socket directory acs
    cannot vouch for) keeps the listing off it too. `ACS_CONTROL_PERSIST=0`
    on the listing itself joins nothing.
- **Why the redial is the exception.** §3 opted out of multiplexing because
  a reconnect can hang on a dead multiplexer (§1.3). That hazard is the
  redial's, not a fresh start's: a redial happens *because* a connection
  died, and the master's connection is very likely the one that died. So a
  redial always gets `ControlMaster=no -o ControlPath=none`.
  The master it may end is the one the lost link **ran on**, which is not
  necessarily the one the transport now points at: an alias is resolved
  again before every redial (§7.3), and by then the destination may be
  another host — whose master is a live connection of somebody else's.
- **When the redial ends the master, and when it does not** (acs-n1m). Only
  when the link it lost was itself a channel on that master, *and* what
  ended the link says the **connection** failed rather than only that one
  channel on it. `LinkEnd` in `client.rs` is the whole of that judgement,
  and it carries only what the serve loop observed:

  | How the link ended | The master |
  | --- | --- |
  | The transport is gone — EOF on its pipes and ssh exited 255, or had not exited 100 ms later; a write to it that failed; the poll watching them failing; or a redial that could not be dialled at all | **Ended.** ssh exits when its connection does; `ServerAliveInterval=0` (§3) leaves that to the TCP stack, so an ssh that has gone is a connection that has gone. 255 is ssh's own failure — its connection, or a master that went — and an ssh still running when the reap gives up is no evidence, which keeps this side's bias |
  | EOF on its pipes, and ssh exited with any other status within 100 ms (acs-b4f) | **Kept.** OpenSSH exits with the remote command's status when the command ends and 255 when ssh itself fails, so this is our channel ending on a connection that said so. The reap waits only on a channel of the master — a redial, which never joins one, is dialled again at once (acs-iyq) — and a mux client exits a moment after its EOF, so the bound is never reached in practice. The install path never gets here: a prelude that exits during an install (§8.1) ends the attempt, not a link |
  | Nothing came back in time — `ACS_DEAD_MS` of silence, `ACS_NETCHECK_MS` after this machine's network moved (§5.3), or a handshake accepted and then quiet | **Ended.** Ambiguous, and deliberately on the blunt side: a master whose TCP died without noticing looks exactly like a network that stopped answering. A network change is the least ambiguous of the three — our own addresses moved, so a connection pinned to the old path is gone with them |
  | Bytes arrived and could not be read as a frame | **Kept.** The connection carried those bytes a moment ago, so it is up; the conversation on this one channel is what broke |
  | The far end said the session ended, that somebody took it over, or that we are refused | **Kept**, and not by this rule: none of those is a lost link. `acs` leaves on them (`Outcome::Exit`) without redialling, so nothing touches the master at all |

  Ending it is the safe direction and stays the default when there is no
  evidence either way: keeping a wedged master strands whoever joins it
  next, where ending a good one only drops the sibling sessions on it —
  each of which redials onto a connection of its own and loses what its
  user had typed (§5.2) for nothing. A master that *is* dead and is left
  up is caught by the next bullet at the cost of one fallback window.
- **A master must answer fast or not at all.** Joining one costs a round
  trip. So when a dial would join a master that is up (the socket is there
  and `ssh -O check` answers), it is given `ACS_CONTROL_FALLBACK_MS` (2 s)
  rather than the usual answer timeout; past that the master is ended and
  the dial made again on a connection of its own, with the whole timeout —
  where a password or a key touch may legitimately take a minute. This is
  what catches the failure a shared master adds: a master whose control
  socket still answers while its TCP connection is dead, which
  `ServerAliveInterval=0` (§3) means it will never notice by itself.
- **Who kills it.** `ControlPersist`, and nothing else, which is why it is
  a bounded number of seconds and never `yes`: an `acs` that is killed
  outright, or crashes, leaves a master that reaps itself
  `ACS_CONTROL_PERSIST` seconds (300 by default) after its last channel
  closes. Nothing is leaked past that window, and no cleanup depends on acs
  running.
- **The socket.** `$ACS_CONTROL_DIR`, else `/tmp/acs-mux-<uid>` — keyed by
  the numeric uid, as the remote's session directory is (§4.1), and *not*
  that directory, which is listed and pruned as session sockets. It is made
  and checked exactly as §4.5 checks that one: `0700`, not a symlink, owned
  by us, with no ancestor a stranger could replace (ssh makes the socket
  itself `0600`). A control socket is an authenticated shell on the far
  end, so every one of those checks is load-bearing, and **any of them
  failing costs the speed-up, never the connection**: acs says so under
  `-v` and dials exactly as it always did.
  The socket's name is a hash of everything that decides *which* connection
  it is — the ssh binary, the user's options, the key in use, the
  destination — so two calls share a master only when they would have
  authenticated the same way. ssh's own `%C` is deliberately not used: it
  hashes the host, port and remote user but not `-i` or `-J`, so two `acs`
  calls naming different keys would share one authenticated connection.
  A format tag in the hash means a master an older acs left is never
  joined by a newer one that would ask for something else; it simply
  expires.
- **Turning it off.** `ACS_CONTROL_PERSIST=0` restores exactly the dial acs
  made before: `ControlMaster=no`, `ControlPath=none`, every call its own
  connection.

**Local forwards (`-L`)** are the one option `acs` does not hand to every ssh
call, and the one whose value it checks before running any:

- **The session's ssh, and no other call.** `acs` makes three kinds of ssh
  call (`Call` in `ssh.rs`): the session transport, a *side* call
  (`acs list <host>`, remote install, ending a session from the menu) and a
  *batch* call (`acs list` over every alias, §7.3). They are separate ssh
  processes, often several at once, so a forward handed to all of them would
  have each one try to bind the same local port. ssh's default
  `ExitOnForwardFailure=no` makes that a warning per call rather than a
  failure — noise on a terminal `acs` otherwise keeps clean, and wrong. `-L`
  is therefore emitted for the session call only, after the user's options.
  The menu's connection *is* the session's (§4.4), so a plain
  `acs -L … host` binds the port once, as soon as it connects.
- **Checked by `acs`, not per dial by ssh.** A malformed spec would otherwise
  be found by ssh on every dial, mid-reconnect-loop, as a line of ssh stderr
  across the session's screen. `acs` parses
  `[bind_address:]port:host:hostport` — an IPv6 literal in `[…]`, an empty
  bind address or `*` for every interface — and refuses a bad one with its
  own error before spawning anything. A spec from the configuration
  (`local_forwards`, below) goes through the **same** checker, when the file
  is read: a bad one is an ordinary configuration error naming its line, not
  ssh stderr in the middle of a reconnect.
- **`local_forwards`: the standing case** (acs-odd, §7.2, §7.4). "This host
  always needs its database forwarded" is a fact about the host, so it
  belongs in the configuration beside the other per-host facts, not in a
  command line retyped every time. `local_forwards` is a list of the same
  specs, globally and per alias, and the alias's list replaces the global
  one the way every other alias setting does.
  - **The command line merges with it rather than replacing it**, because
    `-L` is already repeatable and ssh adds repeated forwards up: naming a
    port for one session is no reason to lose the standing one. A spec given
    on both sides is passed once — ssh would bind the first and warn about
    the second.
  - **Saying "none".** Merging needs a way to say *no* forward, and there is
    one spelling of it everywhere: the value `none`. On an alias
    (`local_forwards: none`, equivalently `[]`) it is a *set* value that
    replaces the global list with nothing, for good. On the command line
    `-L none` drops what is configured for that run only, and any other `-L`
    beside it still applies.
  - **The order of the two decisions in `client.rs` is load-bearing**: the
    setting is merged into the `Transport` *before* `mux::configure` looks at
    it, so a configured forward vetoes the shared master exactly as a typed
    one does (the bullet below). The other order joins a master happily and
    leaves the listener bound after acs has gone.
- **`-o LocalForward=…` still works, and differs.** It is an unchecked
  pass-through like any other `-o`, so it reaches *every* ssh call (the
  duplicate bind above is exactly what it gets wrong), and it takes the
  config file's spelling — `-o LocalForward="8080 localhost:80"`, a space
  where `-L` has a colon. It stays as the escape hatch for what `-L` does
  not accept: unix-socket forwards, whose grammar is ambiguous enough that
  validating it would reject specs ssh takes.
- **A session that forwards anything has no master.** A `-L` asked of a
  *client* of an ssh master is opened by the **master**, which outlives the
  session — so the listener would stay bound after `acs` had exited, for as
  long as `ControlPersist` allows, which is the opposite of what the next
  bullet promises. Rather than special-case the teardown, a transport
  carrying `-L` (or a `-o LocalForward`/`RemoteForward`/`DynamicForward`)
  starts and joins no master at all, and keeps the connection of its own it
  has always had. `acs` says which under `-v`. It makes no difference where
  the forward came from: a `local_forwards` out of the configuration is on
  the transport before the master is decided, so it vetoes it the same way.
- **The forward drops briefly across a redial.** It belongs to the ssh child,
  which dies with the link, and the listening socket goes with it; the next
  dial rebinds it, since the argv is rebuilt from `Transport` every time
  (§5.3). Connections through it do not survive — nothing tunnels their TCP
  state — and if the port cannot be rebound (a second `acs` took it
  meanwhile, a stale `TIME_WAIT`) ssh warns and the session continues
  without it. `ExitOnForwardFailure=yes` is deliberately *not* set: losing
  the shell because a convenience port is busy is the worse trade. Anyone
  who wants the other one can pass `-o ExitOnForwardFailure=yes`, which
  costs a redial loop for as long as the port stays taken.
- **Not a runtime control** (non-goal). Command mode (§6) cannot add or drop
  a forward on a running session: ssh's `~C` prompt is off (`-e none`), and
  a session that forwards anything has no control socket either (the bullet
  above), so there is no channel to reconfigure a live ssh — changing a
  forward means tearing the link down and redialling — and command mode has
  no prompt or line editor to type a spec into.
- **No `-R`, no `-D`.** Only the forward the local user asked for is taken;
  `-o RemoteForward=…` and `-o DynamicForward=…` remain available, with the
  every-call caveat above.

### 7.2 Configuration file

The client reads YAML settings from two files, following the XDG Base
Directory spec, each followed by its **overlay** — the `config.local.yaml`
beside it — for settings that belong to one machine rather than a
`config.yaml` that is shared or synced between machines (acs-o3v6). Any of
the four may be missing; they are read in this order:

1. **global** `/etc/acs/config.yaml` (`ACS_GLOBAL_CONFIG` names another file,
   for packagers and tests), then `/etc/acs/config.local.yaml` (for an
   `ACS_GLOBAL_CONFIG` of another name, `<stem>.local.<ext>` beside it), then
2. **local** `$XDG_CONFIG_HOME/acs/config.yaml`, by default
   `~/.config/acs/config.yaml`, then the `config.local.yaml` beside it.

```yaml
install_on_remote: true        # install acs on a host that lacks it (§8)
update_check: true             # look for a newer release once a week (§7.6)
command_bell: true             # ring the bell when command mode arms (§6.1)
redraw_on_reconnect: true      # send Ctrl-L after reconnecting (§5.2)
reachability_timeout: 500ms    # how long hosts have to answer a ping (§7.3)
reachability_tcp: false        # check the ssh port instead of pinging (§7.3)
persist: false                 # wait for a lost host, pinging it (§5.3)
reachability_interval: 5s      # how often a lost host is pinged (§5.3)
local_forwards:                # ports every session forwards, as -L (§7.1)
  - 8080:localhost:80
title_prefix: "{alias}: "      # before every window title (§5.4); default none
aliases:                       # acs devbox tries its hosts in order
  devbox:
    - host: devbox.lan
      reachability_check: true # ping once first (the default)
    - host: devbox.example.com
      user: michel             # otherwise ~/.ssh/config decides
      identity_file: ~/.ssh/id_outside # this host's ssh key (-i)
      persist: true            # wait for this host when it is lost (§5.3)
      prefer: true             # used over devbox.lan when both answer (§7.3)
      knock: 7000,8000:udp,9000 # knock first, as knockd expects (KNOCK_DESIGN)
      title_prefix: "[{host}] " # this host's title prefix, over the alias's
    - host: devbox.site
      local_networks:          # first when THIS machine is on one of these
        - 172.16.0.0/16
  lab:                         # an alias with settings of its own
    identity_file: ~/.ssh/id_lab # the key of every host naming none
    user: svc                  # the login name of every host naming none
    redraw_on_reconnect: false # over the global setting, for this alias
    reachability_timeout: 2s   # so is this
    reachability_tcp: true     # its hosts drop pings: try their ssh port
    persist: true              # and this, unless an entry says otherwise
    reachability_interval: 30s # and this
    prefer_local_network: true # hosts on this machine's networks first
    local_forwards:            # over the global list; `none` for no forward
      - 5432:db.internal:5432
    title_prefix: none         # no prefix for this alias's windows
    knock:                     # every entry's knock, unless it sets its own
      sequence: 7000,8000,9000
      wait: 500ms              # after the last knock (default 200ms)
    hosts:
      - host: lab.lan
      - host: lab.example.com
        knock: none            # this one has no knockd
```

- **Merging**, file by file in that order: a setting in a later file
  replaces an earlier one — an alias's own settings too, so the local file
  overrides the global one and an overlay its `config.yaml`; mappings
  (`aliases`) merge key by key; lists (an alias's hosts) concatenate,
  earlier entries first. An empty value (`key:`) sets nothing.
- **Errors are not defaults**: a malformed file, an unknown key or a value of
  the wrong type stops the client with the file and line
  (`~/.config/acs/config.yaml:3: install_on_remote: expected true or false`).
  `--help` and `--version` do not read the files. The aliases' key was
  once `hosts`; a file that still says so is refused with
  `<file>:<line>: 'hosts' is now 'aliases': rename the key`, not as an
  unknown key. The words keep one meaning each: `aliases` maps alias names
  to their definitions, an alias's `hosts` lists its ways to reach it, and
  each entry's `host` is one address for ssh.
- **`install_on_remote: false`**: when the prelude reports `ACS-NEED` (§8)
  the client installs nothing; it says which host lacks which version, where
  the setting came from, and exits with the install-failed code (254).
- `aliases` is parsed and validated: `host` is required, `user`,
  `identity_file`, `reachability_check` (default `true`), `prefer`
  (default `false`, §7.3), `persist`, `local_networks` (§7.3), `knock`
  and `title_prefix` are optional, and one entry may be
  written without the list. How an alias is resolved is §7.3.
- **An alias's own settings**: an alias is a list of entries (or one entry,
  a mapping with `host`), or a mapping of its settings — `identity_file`,
  `user`, `redraw_on_reconnect`, `reachability_timeout`, `reachability_tcp`,
  `persist`, `reachability_interval`, `prefer_local_network`,
  `local_forwards`, `knock`, `tunnel_via` and `title_prefix` —
  and its `hosts`, that list. The list form
  stays the usual one; the mapping is only needed for a setting shared by
  the entries. A file may give the mapping without
  `hosts`, to set the key (or another setting) of an alias whose hosts are
  in the other file, but an alias with no host in either is an error (at
  its first definition). An `identity_file` is one path, not a list:
  several keys are a job for `~/.ssh/config`.
- **`reachability_timeout`** is a duration: `500ms`, `0.5s`, `2s`, or a
  bare number of seconds (`0.5`), to the millisecond, from 1 ms to 60 s;
  anything else is an error. The default is `500ms`, and an alias's own
  value replaces the global one (§7.3). `acs config` writes it back as
  `500ms` or `2s`. `reachability_interval` is written the same way, from
  100 ms to an hour (default `5s`).
- **`persist`** (§5.3) is true or false at three levels: a host entry's
  beats its alias's, which beats the global one; `--persist` and
  `ACS_PERSIST` beat them all.
- **`title_prefix`** (§5.4, acs-1ncw) is the text put in front of every
  window title the program sets, at the same three levels as `persist`
  (entry over alias over global), with a non-empty `ACS_TITLE_PREFIX` over
  them all. `none` is no prefix — the default, and how an alias or an entry
  turns off one set higher up. Its placeholders are `{alias}` (the alias,
  or the host when there is none, so a bare `acs user@host` has one too),
  `{host}` (the host dialled), `{user}` (the login name the destination
  names; empty when `~/.ssh/config` decides) and `{session}`. Any other
  `{…}`, an empty value or a control character (which would end the title
  it goes into) is an error naming the line; quote a prefix that ends in a
  space (`"{alias}: "`).
- **`local_forwards`** (§7.1, acs-odd) is a list of `-L` specs, globally and
  on an alias, written as a YAML list or as one value with commas between
  the specs (`8080:localhost:80, 5432:db:5432`) — a spec has no comma in it,
  so the two forms mean the same. The alias's list replaces the global one;
  the value `none` (or `[]`) is the empty list, which is a *setting* and so
  says "nothing at all", where an empty value (`local_forwards:`) sets
  nothing and leaves the global list in place. Each spec is checked when the
  file is read, by the checker `-L` uses, and the command line's own `-L`
  specs are added to whatever is left. It is never a **host entry's**
  setting: a forward belongs to the session, not to one of the addresses
  the session might be reached at.
- **`knock`** ([KNOCK_DESIGN](KNOCK_DESIGN.md) §6.1) is a host entry's
  setting and an alias's, never a global one: a sequence
  (`7000,8000:udp,9000`), or a mapping of `sequence`, `delay`, `wait` and
  `host`, where any other key is an error listing those four. The entry's
  replaces the alias's **whole**, never key by key; `none` drops the
  alias's, and an empty value sets nothing. `--knock` and `ACS_KNOCK` beat
  both. Checked when the file is read, and knocked before every dial that
  opens a connection (KNOCK_DESIGN §3.1); checked against a real knockd in
  `tests/knockd.rs` (VERIFICATION).
- **`tunnel_via`** (§7.3, acs-s9hl) is an alias's setting only: the name
  of another alias, checked once every file is read (`Config::check`, so
  the alias may come from another file). One that names no alias, or a
  chain that comes back round to an alias already in it (itself
  included), is an error naming the setting's file and line and the
  cycle (`f -> g -> h -> g`).
- Only the local client reads the files; `_proxy`, `_master` and `_install`
  never do.

**Parser.** The files use a small subset of YAML — block mappings and lists,
plain and quoted scalars, one-line `[…]`/`{…}`, comments — parsed by hand in
`yaml.rs`, which refuses anchors, tags, directives, block scalars, multi-line
flow collections and a second document with the line they are on. A key may
be separated from its value, and a comment from what precedes it, by a space
or a tab, as YAML 1.2 says, and a leading byte-order mark is skipped; a tab
for *indentation* is still refused, with that advice.
The tree keeps every node's line and the comments and `---`/`...` markers
around it, so a file rewritten by the client keeps its comments and order.
A space or a tab ends a marker; anything but a comment after one is refused
with its line, since it could only be a top-level scalar or flow node, never
the mapping a configuration is.
Measured on the release profile, a minimal load-and-dump binary grows by
about 100 KB with `yaml-rust2` and 150 KB with `serde_yaml`, and neither
keeps comments; the hand-written parser adds 17 KB to `acs` (slim build
490 → 507 KB).

### 7.3 Host aliases

`acs [user@]<name>`, where `<name>` is a key of `aliases` (§7.2), connects to
one of the alias's entries instead of `<name>`:

- Entries are chosen **in order**: the first that answers a ping is used. One
  with `reachability_check: false` is used without a ping, for hosts that
  drop ICMP, as soon as every entry before it has not answered.
  - The ping is the system's (`ACS_PING`). macOS's is IPv4-only and exits 68
    ("cannot resolve") for an IPv6 address, so that answer is taken as "ask
    `ping6`" (`ACS_PING6`), which takes no timeout flag — acs's own deadline
    ends it. Linux's ping is dual-stack and never exits that way.
- **Preferred entries** (`prefer: true`) come first: the order is the
  preferred entries, then the rest, each group in configured order
  (`alias::ranked`; `acs config host list` shows it). So a preferred host
  that answers wins over an earlier unpreferred one that answered first —
  the choice waits for the preferred hosts' pings up to the deadline — and
  one that does not answer leaves the choice to the rest, in order. Several
  entries may be preferred; a preferred entry with
  `reachability_check: false` is used at once, as if listed first. This
  also lets a user's file pick the primary host of an alias whose other
  entries come from the global file, listed ahead of its own (§7.2). `-v`
  says when a host was used because it is preferred.
- **On a local network** (`prefer_local_network: true`, global or per
  alias, default off): entries whose host is on a network this machine is
  on are local. The rank is the local entries — by either of the two
  tests below — then `prefer`, then configured order. The
  client's networks are its up interfaces' addresses with their prefixes
  (`getifaddrs`: an IPv4 netmask, an IPv6 prefix length; `netmatch.rs`),
  leaving out loopback, link-local (it needs a scope) and a /0; a host is
  on one when any address its name resolves to (A and AAAA, the system
  resolver) falls inside it. Example: at home on 192.168.1.0/24, with
  `devbox.lan` resolving to 192.168.1.20, `devbox.lan` is used even when
  listed after `devbox.example.com`. A matched host must still answer its
  ping (unless `reachability_check: false`): the match only ranks it.
  - The names are resolved while the hosts are pinged, all at once and by
    the same deadline (`reachability_timeout`), so choosing still takes at
    most one deadline; every checked host is pinged, since the rank is
    known only once the names are. A name that does not resolve in time,
    or on no local network, is ranked as without the setting.
  - `-v` names the network a host is on (`devbox.lan is on the local
    network 192.168.1.0/24`) and says it when the host is used.
  - A redial resolves the alias again (below), so after a network change
    the match is made against the networks the machine is on then.
- **Local to the caller** (`local_networks` on a host entry, acs-9yv): an
  entry that names networks is ranked with the local ones exactly when one
  of **this machine's own** addresses falls in one of them — the same test
  as above run the other way round, this machine's addresses against the
  entry's networks instead of the host's against this machine's. It answers
  the question `prefer_local_network` cannot: an interface's prefix is
  narrower than a site, so from 172.16.1.65/24 a host at 172.16.8.2 is on
  another network although both are at the same site; `local_networks:
  [172.16.0.0/16]` on that entry makes it the one used *from the site*.
  - The direction is the whole point. Testing the **host's** address
    against the list, as acs-c9d did, ranks that host first wherever the
    caller is — 172.16.8.2 is inside the /16 from a café as much as from
    the office — and the ping gate hides the mistake behind one wasted
    `reachability_timeout`. The caller's address is the one that says
    where you are.
  - It is a **host-entry** setting, in `HOST_KEYS` beside `prefer` and
    `persist`, with no global or per-alias form: "prefer *which* host when
    I am on network X" does not parse without naming the host. A file that
    still sets it globally or on an alias is a plain unknown-key error
    (§7.2) — acs is not in production, so there is no compatibility form.
  - It does **not** need `prefer_local_network`, and is not disabled by
    its absence: the caller-side match needs no name resolution, so there
    is no cost to gate. `prefer_local_network` stays what it was, the
    switch for the lookups its own direction requires.
  - The list is written as a YAML sequence or as one value separated by
    commas, and the address in an entry need not be the network's own, the
    prefix deciding (`172.16.8.2/16` is `172.16.0.0/16`, which is how it is
    written back). A network that is not in CIDR form, is a /0, or is
    loopback, link-local or unspecified is a configuration error naming the
    file and line (`LocalNet::parse`).
  - Several entries may match; among the local ones the configured order
    decides, as `rank` is a stable sort. An entry may be local both ways at
    once, and then the host's own network is the one reported, being the
    statement about the host itself. `-v` distinguishes them: `this machine
    is on 172.16.0.0/16, so devbox.lan is local` against `devbox.lan is on
    the local network 192.168.1.0/24`.
  - Because it needs no lookup, an alias whose locality is only caller-side
    is ranked **before** anything is pinged, so only the hosts that could
    be chosen are pinged at all — `prefer_local_network` has to ping them
    all, the rank being unknown until the names resolve.
- The pings run **at once**: every entry with `reachability_check: true`
  (the default) that could be chosen — those before the first unchecked
  one — is pinged when the alias is resolved, each from a thread of its
  own. Entry *k* is taken as soon as it has answered and every checked entry
  before it has not, so the choice is exactly the one trying them one after
  another would make, only in at most one deadline instead of one per host.
  A later host that answers first waits for the earlier ones; `-v` lines
  and the "tried …" error keep the configured order.
- **Every entry accounts for itself** under `-v` (acs-qis): one line each,
  so a host missing from the output means a host missing from the
  configuration. Beyond the lines above — the locality of an entry, the
  key, the login name, a host that did not answer, the one that was used —
  the entries the choice never reached are named too, after the "using"
  line and in rank order, continuing the walk that made the choice:
  - `<host> not tried: <chosen> was chosen first` — it is ranked behind the
    entry that was taken, so the trial loop stopped before it. It was in
    the running: had the entries before it all failed to answer, it would
    have been pinged.
  - `<host> not tried: it is listed after <unchecked>, whose
    reachability_check is off` — it is ranked behind an entry that is taken
    without a ping, so it was pruned before anything was pinged
    (`candidates`) and could not have been chosen however the pings went.
    This is the reason worth giving over the one above, and `alias::untried`
    gives it whenever the unchecked entry is not itself the one chosen (when
    it is, the entries behind it were simply beaten to it).
  - Nothing is added on the **failure path**: with no unchecked entry there
    is nothing to prune, so every entry was reached and already says why,
    and the error names them all.
  - It is one level: `-v` shows all of it. `args.verbose` counts the flag
    (`-vv`) but nothing reads the count — a second level is worth adding
    when a single one is shown to be too noisy, not before.
- **The deadline** is `reachability_timeout` (§7.2): 500 ms by default, the
  alias's own value over the global one. An answer after it counts as none.
  acs keeps the deadline itself, to the millisecond, since macOS `ping -t`
  and BusyBox `-W` take whole seconds (and iputils `-W` fractions only in
  newer releases): it runs `ping -c 1` with a backstop of its own a second
  or more past the deadline (`-t` on macOS, `-W` on Linux), and when the
  deadline passes kills and reaps it. Once a host is chosen the others'
  pings are not waited for; they end at the deadline. `ACS_PING` names
  another program, which is how the tests avoid ICMP.
- **The entry used last here** (acs-zpj): a higher-ranked host that is
  down where you are — `devbox.lan` away from home — costs the whole
  deadline on every connection, the choice waiting for its ping. So acs
  remembers which entry it chose, per alias and **set of local networks**,
  and on those networks takes that entry **as soon as its own ping
  answers**, not waiting for the ones ranked before it
  (`alias_memory.rs`, `alias::resolve_remembering`).
  - *The place* is this machine's usable networks (`getifaddrs`, as for
    `prefer_local_network`, or `ACS_NETWATCH_NETS` as the watcher reads
    them), each in network form, sorted: a new lease on the same subnet is
    the same place; a network more or less — a VPN up, a second interface
    — is another. On no usable network nothing is remembered or recalled.
    `user@<alias>` shares the alias's memory.
  - *What is remembered* is the chosen entry's `host`, and only when it was
    **not first in the rank**; a choice of the first-ranked entry forgets
    the memory instead, since there was no wait to save. A choice made
    without answers (none reachable) leaves it as it was.
  - *It is still pinged*, not dialled blind: ssh to a host that is down
    takes its `ConnectTimeout`, far longer than the wait saved. An entry
    with `reachability_check: false` is taken at once. Every other entry is
    still pinged, as before, by the same deadline.
  - *The entry used last is down*: its ping fails or the deadline passes,
    and the walk goes on as without the memory, from the same pings — so
    it costs nothing beyond the one deadline the walk has anyway. What was
    chosen instead is remembered.
  - *A higher-ranked host back up*: the connection stays on the remembered
    entry (the entries are ways to reach one machine), and the usual
    choice is still made from the same pings, by the same deadline, on a
    thread the connection does not wait for, and remembered — here the
    higher-ranked host, so the next connection waits for it again. A
    process that ends before the deadline (a short `acs list`) leaves the
    memory as it was; the next longer one corrects it.
  - *The configuration changed*: a remembered host that is no longer an
    entry of the alias, or is ranked behind an unchecked one so that it
    could not be chosen, is ignored, and the choice made replaces it.
    Several entries with the same `host` are taken by the first of them.
    With `prefer_local_network`, the rank waits for the names to resolve;
    the remembered entry does not.
  - *The file* is `$XDG_STATE_HOME/acs/aliases` (default
    `~/.local/state/acs/aliases`): a line per memory, `alias`, `host` and
    the networks separated by tabs, newest first, at most 64. It is a
    hint: a line that does not parse is dropped, an unreadable file is
    empty, and a whole new file replaces it on each change (written beside
    it and renamed). A file that cannot be written leaves the memory as it
    was, and `-v` says why (`cannot remember the choice in …`). Since only
    a configured entry can be taken through it, an edited file can choose
    among the alias's hosts and nothing else. Threads of one process
    (`acs list` over every alias) take turns; between processes the last
    write wins, losing at most a hint.
  - `-v` says it: `devbox.example.com was used last on these networks`,
    then the "using" line, then for every other entry `<host> not waited
    for: <host> was used last on these networks` (acs-qis's one line per
    entry). On the walk without it, the lines are the usual ones.
  - With `reachability_tcp` (below) the entry used last is checked on
    its ssh port like every other entry, and taken as soon as it
    connects; the memory itself is the same.
- **The ssh port instead of a ping** (`reachability_tcp: true`, global or
  per alias, default off; acs-fbes): a checked entry is checked by a TCP
  connect to the port ssh would dial, instead of a ping. It is the truer
  signal — it is what the dial needs, and a host whose sshd is down
  answers pings — and it works where ICMP does not: a host that drops
  pings needs no `reachability_check: false`, and a network that filters
  ICMP no longer reports a reachable sshd as down.
  - *The port* is `ssh -G <destination>`'s `hostname` and `port`, so
    `~/.ssh/config` decides it as it decides the dial (`Host`, `Match`,
    `HostName`, `Port`). The destination is the entry's, `user@host` when
    it has a user, since a `Match user` may change either. `--ssh`, else
    `ACS_SSH`, names the program, and the command line's own ssh options
    (`-p`, `-F`, `-J`, `-o`, `-i`) go before the destination, as in the
    dial (acs-nhrq): `acs -p 2222 devbox` probes port 2222, and a `-J` or
    `-o ProxyJump=…` there makes the entry pinged, as below. All five are
    passed: `-G` only prints the configuration they make, and an option
    ssh rejects there (a bad `-o`) would fail the dial as well, so the entry
    is reported down either way.
  - *The deadline* is the ping's: `ssh -G` (killed at it, as a ping is),
    the name's lookup (the system resolver, given up on at it) and the
    connect all share one `reachability_timeout`, from a thread per entry
    as the pings have. Every address of the name is tried at once and the
    first to connect answers; the connection is closed straight away,
    which sshd logs as a connection closed before authentication. An
    `ssh -G` costs a process per entry, as a ping does, and it runs in
    the same thread, so choosing still takes at most one deadline.
  - *Through a proxy*: an entry whose `ssh -G` names a `ProxyJump` or a
    `ProxyCommand` (other than `none`) has no port acs could connect to —
    the dial goes to the jump host, not to it — so it is **pinged**, by
    its `host`, as without the setting, in what is left of the same
    deadline. That keeps the setting from changing anything for those
    entries; one the ping cannot reach either is the job of
    `reachability_check: false`, as it was. `-v` says so: `jumped answers
    ping (ssh reaches it through a proxy), using jumped`.
  - *Off by default*: it runs ssh once more per entry, and every
    existing alias keeps its behaviour. A setting rather than per entry,
    since the entries of an alias are usually on similar paths; an entry
    that needs neither stays `reachability_check: false`.
  - `-v` names the port: `devbox.lan does not answer on port 22 within
    500ms`, `devbox.example.com answers on port 2222, using …`; an
    `ssh -G` that fails or does not answer in time reads `does not answer
    on its ssh port (ssh -G named none)`. `acs config host list` shows
    `tcp` in the CHECK column for those entries.
  - It is for an alias's entries only. A plain host waited for with
    `persist` (§5.3) is still pinged.
- The chosen entry becomes the ssh destination: `user@host` if it has a
  `user` — its own, else the alias's `user` (acs-h4p4) — otherwise `host`,
  so `~/.ssh/config` decides the login name. The destination's login name
  is the one ssh uses over a `-o User` of the user's, so the order is:
  `user@<alias>` on the command line, the entry's `user`, the alias's
  `user`, then `-o User` and `~/.ssh/config`.
- **`user@<alias>`** goes through the alias the same way — same order, same
  pings, same fallback — and logs in as `user` on whichever entry is chosen,
  replacing the entry's own `user` and the alias's. The destination is
  split at its **last** `@`, as ssh splits it (`a@b@devbox` is user
  `a@b`); an alias cannot contain `@` (§7.2), so the split is never
  ambiguous. `-v` says the login name came from the command line.
- **The ssh key** is the first of: a key on the command line (`-i` or
  `-o IdentityFile`, §7.1), the chosen entry's `identity_file`, the alias's
  `identity_file`. Only that one is passed; with none, ssh chooses as usual
  (`~/.ssh/config`, the agent). A leading `~/` (or a bare `~`) is expanded
  with `$HOME` by `acs`, as the shell expands a typed `-i`; `~user/…` and
  relative paths go to ssh as written (ssh tilde-expands `-i` itself, from
  the password database rather than `$HOME`). `-v` names the key and where
  it was set, or says the command line's replaces it. ssh still offers the
  agent's and its default keys after it unless `IdentitiesOnly` is set.
- **Ctrl-L after reconnecting** (§5.2): the alias's `redraw_on_reconnect`,
  when it has one, replaces the global setting for sessions reached through
  it, as `<alias>` or `user@<alias>`; `ACS_REDRAW_ON_RECONNECT` still wins.
- **None answers**: the client names every host it tried and exits with the
  unreachable code (255) without calling ssh — or, persisting (§5.3),
  pings them every second for the first 30 pings, then every
  `reachability_interval`, until one answers (§5.3).
- It applies to every ssh call — the session (and the install it carries),
  `acs list` — since they
  share one destination and key. `-v` says which entry was chosen and why.
- **Redial**: a reconnect (§5.3) resolves the alias again, so after a network
  change the client reaches the host through whichever address answers now.
  A change of host is always shown (`devbox: now using … (was …)`). The
  session is found only if the new address is the **same machine**: entries
  of one alias should be ways to reach one host; if they are different
  machines, the redial reports that the session has ended. A redial of
  `user@<alias>` keeps the user; the key follows the entry, so a redial onto
  a fallback host uses that host's key (or the alias's).
- Messages and the `reattach with: acs <name>` hints use the name as given
  (`devbox`, `me@devbox`), not the resolved host.
- A name that is not an alias, with or without `user@`, behaves exactly as
  before.
- **A host whose name is also an alias** is reached by another name for it —
  its FQDN or address (`acs devbox.example.com`). To keep a `~/.ssh/config`
  `Host devbox` in play, list it in the alias (`- host: devbox`): an entry's
  `host` goes to ssh as is and is never itself resolved as an alias.

**Every alias at once.** `acs list [ssh options]` without a host lists the
sessions on every alias of the configuration (`list.rs`):

```text
HOST    NAME  STATE     WHO           IDLE  AGE  COMMAND
devbox  main  attached  michel@mbp    3s    2h   /bin/zsh -l
devbox  work  detached  (michel@mbp)  4m    1d   htop
no sessions on nas
no sessions on pi (acs 0.4.0 is not installed there)
acs: lab: no host for 'lab' is reachable (tried lab.lan)
```

- Each alias is resolved as above, pings and fallbacks included, and asked
  with the same `_proxy --list` side call as `acs list <alias>`. The
  aliases are asked **in parallel**, a thread each, so a slow or dead host
  holds up only its own line; each has the redial's answer limit (§5.3:
  30 s, `ACS_DIAL_TIMEOUT_MS`) for the whole exchange, not only for the
  marker. (`acs list <host>` bounds its whole exchange the same way, with
  the first connection's 120 s.) A host acs already has a master up for
  is asked on it, without a handshake; no master is ever started for a
  listing (§7.1, acs-hmv).
- **No prompts**: several ssh cannot share the terminal for a password or a
  host key, so these calls put `-o BatchMode=yes -o ConnectTimeout=10`
  before the user's options (`ssh::BATCH_OPTS`). A host that needs a
  password fails here and is listed on its own with `acs list <alias>`.
- **Output**: one table with the alias in a HOST column, in configuration
  order, then a line for each alias with no sessions or without acs of this
  version, on stdout. An alias that could not be asked gets an
  `acs: <alias>: <why>` line on stderr, not a failed command.
- **Exit status**: 0 when every host answered — one without acs answered,
  as it does for `acs list <host>` — and the unreachable code (255) when
  any did not. With no aliases configured there is nothing to list: it says
  how to add one and exits with the usage code (2) — from the table and
  from the menu alike. It tells two cases apart: no configuration file at
  all (`no configuration (looked for /etc/acs/config.yaml and
  ~/.config/acs/config.yaml)`, the two paths §7.2 reads), and a file,
  empty or not, that defines no alias (`no host aliases in the
  configuration`).
- **Spawns are serialized** (`sys::spawn`): without `pipe2` (macOS) the
  standard library marks a child's pipes close-on-exec only after creating
  them, and a child another thread forks in between would hold one host's
  pipe open, so that host's list would not end until the other child did.

**The session menu on every host.** The table is what `acs list` prints
into a pipe. In a terminal (stdin and stdout both ttys) it is the session
menu of §4.4 over every alias, with the table's HOST column (`pick.rs`
`every_host`, `menu.rs` rows grouped by host):

```text
acs: detached sessions on every host

     HOST    NAME  STATE     WHO           IDLE  AGE  COMMAND
> 1  devbox  work  detached  (michel@mbp)  4m    1d   htop
  2  nas     main  detached  (michel@mbp)  2h    3d   /bin/zsh -l
     exit

     asking pi…
     lab: no host for 'lab' is reachable (tried lab.lan)

1-9, or ↑↓ jk and Enter: attach   .: all   x: end   n: new there   Esc: leave
```

- The hosts are asked as for the table — resolved, in parallel, BatchMode,
  the redial's answer limit — and each host's rows come in **as it
  answers**: the threads wake the menu through a pipe, so a slow host holds
  up only its own `asking …` line. Rows keep configuration order; the
  cursor stays on its session as rows arrive above it (while nothing has
  answered it rests on *exit*, and the first rows to come take it).
- A host with no row to offer gets a line under the rows, as the table
  prints it: no sessions, only attached ones while `.` hides them (`.`
  shows them), not installed, unreachable or a bad reply.
- The keys are the one-host menu's. Enter or a number attaches as
  `acs <alias> <session>` does: the menu is left, the alias resolved again,
  and the ordinary session call made with its key and user — the one that
  may prompt. `.` shows attached sessions too, a takeover asking first.
- `x` ends a session on its row's host over a short `_proxy --pick` call
  of its own, in BatchMode (the menu holds the terminal), and refreshes
  only that host's rows. A host that needs a password is reached for this
  with `acs <alias>`.
- There is no *new session* row (it would need a host); `n` makes a new
  numbered session (as `--new`) on the host of the row under the cursor.
- `acs list <host>` in a terminal is that host's menu of §4.4, shown even
  with nothing detached (plain `acs <host>` then creates a session
  instead); into a pipe it is that host's table.

**Tunnelling through another alias** (`tunnel_via: <alias>`, acs-s9hl).
An alias whose hosts are only reachable from another machine names the
alias of that machine; `acs <alias>` then dials its host through the jump
host, as `ssh -J`:

- **The jump host is resolved first**, by the same `alias::resolve` as
  `acs <via>` — pings, `prefer`, `local_networks`, `reachability_tcp`, the
  remembered entry — with its own login name and key, never the command
  line's `user@`, which is the destination's. Its chosen entry becomes the
  `-J` hop `[user@]host` (an IPv6 literal in brackets). No jump host
  answering is the usual "no host for '<via>' is reachable", and nothing
  is dialled.
- **The tunnelled alias's own hosts are not pinged**: a ping from here
  says nothing about a host behind the jump (and ProxyJump hosts were
  already pinged rather than port-probed, above). Every entry is taken as
  unchecked, so the first in rank is used — `prefer` and a caller-side
  `local_networks` still rank them; `prefer_local_network`'s host lookup
  is skipped (the name is the jump host's to resolve), and nothing is
  remembered, there being no wait to save. `-v` says `using <host>
  (reached through tunnel_via, so not checked from here)`, after `tunnelling
  through <hop> (tunnel_via <via>, <file>:<line>)` and, from the client,
  `ssh -J <chain>`.
- **A jump host that is this machine is dropped** (acs-ios4): when the
  first hop's host resolves (within `reachability_timeout`) to loopback or
  to one of this machine's own interface addresses, going through it
  would be an ssh back into ourselves — run on goratschin, `acs fellmer`
  did exactly that and failed. The alias is then dialled as without
  `tunnel_via`, its hosts checked from here as usual, and `-v` says
  `<hop> is this machine, not tunnelling through <via>`. An address merely
  on one of this machine's networks is another machine and still a hop;
  in a chain only the first hop can be dropped.
- **Chains**: the alias gone through may have a `tunnel_via` of its own;
  each level is resolved the same way and the hops join in order,
  `-J a,b`. A cycle is refused when the file is read (§7.2) and again
  before resolving, for a configuration built another way.
- **Every dial** — session, redial, side and batch calls, `ssh -G` for the
  route, `ssh -O`, `acs cp` and its relay, the remote install — gets the
  `-J` from `Transport::opts`, and acs's own master is keyed on it
  (`mux::socket_name`), so a different jump host is a different master. A
  redial resolves both aliases again, so a network change moves the jump
  too (`now using <host> through <chain> (was <host> through <chain>)`).
- **The command line wins**: a `-J`, `-o ProxyJump` or `-o ProxyCommand`
  given to acs replaces the alias's jump (ssh refuses a second `-J`).
- **What `-J` cannot carry**: the jump host's `identity_file`, port and
  other options are not passed — ssh reads them from `~/.ssh/config` for
  the jump host. A knock is refused through the jump unless `knock.host`
  names what to knock (KNOCK_DESIGN §5), since `ssh -G` reports the route
  as proxied.

### 7.4 `acs config`

`acs config …` reads and edits the files of §7.2, so nobody has to remember
their YAML shape:

| Command | Effect |
| --- | --- |
| `show` | the merged configuration as YAML, each value commented with its file and line (or `default`) |
| `get <key>` / `set <key> <value>` / `unset <key>` | one setting (`install_on_remote`, `update_check`, `command_bell`, `redraw_on_reconnect`, `reachability_timeout`, `reachability_tcp`, `persist`, `reachability_interval`, `prefer_local_network`, `local_forwards`); `set` checks the type |
| `host list` | every alias and its hosts, in the order they are tried, with the user and key each is reached with (its own or the alias's) and where each is defined |
| `host add <alias> <host> [--user U] [--identity-file K] [--no-reachability-check] [--prefer] [--persist] [--local-networks N,N] [--knock SPEC]` | append an entry, so repeated adds give an alias its fallback hosts in order. `--local-networks` is checked as the file form is (§7.3) and written back masked; `--knock` takes the spec of KNOCK_DESIGN §6.2 and is written as the scalar form when the timing is the default |
| `host remove <alias> [<host>]` | remove one host (the alias goes with its last one, settings and all), or the alias |
| `host set <alias> <setting> <value>` / `host unset <alias> <setting>` | one of the alias's own settings (§7.2, §7.3): `identity_file <K>`, `user <login>`, `redraw_on_reconnect true\|false`, `reachability_timeout <duration>`, `reachability_tcp true\|false`, `persist true\|false`, `reachability_interval <duration>`, `prefer_local_network true\|false`, `local_forwards <spec>,<spec>\|none`, `knock <spec>\|none`, `tunnel_via <alias>` (checked); `set` rewrites a list-form alias as the mapping of its settings and `hosts`, `unset` of its last setting turns it back into a list |
| `path` | the four files, in the order they are read, and whether they exist |

- A setting that is a **list** — `local_forwards` (§7.1) — is given to `set`
  as one value with commas between its items, since an argument is one
  value; it is written back as a one-line YAML list, read back by `get` in
  the comma form again, and `none` is the empty list at both ends.
- Edits go to the local file; `--global` edits the global one (and needs
  write access to it — the error says to use sudo); `--local-file` edits the
  overlay beside whichever of the two is picked instead, so
  `--global --local-file` edits `/etc/acs/config.local.yaml`. `config.yaml`
  stays the default target: it is the file people share, the overlay the
  exception they reach for.
- An edit changes the YAML tree (`yaml.rs`), not the text, so comments,
  blank lines and the order of everything else survive; indentation is
  written as two spaces. The result is parsed and validated again before it
  replaces the file (atomically, keeping its mode), so an edit never saves a
  file the client would refuse — nor overwrites one that is already broken.
  A path that is a symlink is resolved first, so a configuration kept in
  dotfiles is edited where it really lives and the link survives.
  An edit holds `flock(<file>.lock)`, beside the file the path leads to,
  from the read to the rename, so two edits at once both land rather than
  the second dropping the first (acs-f6nd); the lock is a separate file
  because the rename puts a new inode in the configuration's place.
  It is also checked merged with the other files, so the hosts under an
  alias's key in one file cannot be removed from the other; `host set` on an
  alias that has no host yet says to add one first.
- Removing something that lives in another file fails with a pointer to
  the last file that sets it, and the flags that pick that file
  (`it is set in /etc/acs/config.yaml:1 (use --global)`,
  `… (use --global --local-file)`,
  `… (use neither --global nor --local-file)`).
- `config` is a reserved **first** argument (as are `upgrade`, §7.5,
  `list`, §7, and `cp`, for copying files: local copies, uploads,
  downloads with resume, copies between two hosts relayed through the
  client, decision 15, remote wildcards, decision 16, and local and
  remote sources in one copy or downloads from several hosts, run in
  parts, decision 17). A
  host literally called `config` (or `upgrade`, `list` or `cp`) is reached
  as `user@config`, or with any option before it (`acs -p 22 config`);
  `acs list list` lists a host called `list`. The binary run under the name
  `acscp` is reserved the same way, for the copy.

### 7.5 `acs upgrade`

`acs upgrade [--version X.Y.Z] [--check]` replaces the running acs with the
latest (or the given) GitHub release (`release.rs`, `upgrade.rs`):

- **The checksums are signed, and the signature is checked before they
  are believed** (acs-o9v, `signature.rs`). The checksums and the archives
  come from the same place, so on their own they prove only that an archive
  matches what that place said it should be. Anyone able to write to the
  release — a leaked token, a taken-over account, a hostile runner —
  replaces both files; `acs upgrade` then verifies happily, **runs** the
  binary to check it works, renames it over `~/.local/bin/acs` and installs
  it onto every remote the user connects to afterwards. So the release
  script signs `SHA256SUMS` with `ssh-keygen -Y sign` in the `acs-release`
  namespace, publishes `SHA256SUMS.sig` beside it, and both `release.rs`
  and `scripts/install.sh` check it against a public key they carry before
  reading a single checksum out of the file.
  - **`ssh-keygen`, not minisign or cosign**: acs is an ssh tool, so a
    machine that cannot run `ssh-keygen` cannot run acs — the verifier is
    there by construction, on the client and in the one-line installer,
    which runs before acs exists and can use only what the host already
    has. It also keeps a signature verifier out of the binary, which
    carries no cryptography beyond its own SHA-256 and has two
    dependencies. cosign's keyless flow needs OIDC in CI, and this repo has
    none: releases are published from a laptop.
  - **The namespace** (`-n acs-release`) means a signature made by the same
    key for something else — a git commit — is not a release signature.
    The allowed-signers line names it too, so both ends agree.
  - **Every failure is a refusal**: no `ssh-keygen`, no `SHA256SUMS.sig`, a
    signature that does not verify, and a build with no key in it all stop
    the upgrade. There is deliberately no path that skips the check, and a
    test asserts the built-in key is not empty. The same key is in
    `install.sh` — `cargo xtask package` substitutes this build's key and
    releases URL into the copy it publishes, so the installer beside a
    release always agrees with the binaries in it (acs-x57) — and two tests
    assert the two have not drifted: one on the checked-in script, one on
    the packaged copy. There is no `ACS_RELEASE_KEY` for the installer, and
    VERSIONING.md "The packaged installer" says why: a script piped into
    `sh` has no command line to put the opt-out on.
  - **Which key is built in is itself a choice**: a build with
    `ACS_DEFAULT_RELEASE_KEY` set bakes in another one, beside the
    `ACS_DEFAULT_RELEASES_URL` it belongs to, for a fork that signs its own
    releases (VERSIONING.md, "Forking"); whichever it is, it is the key the
    packaged `install.sh` carries. Unset it is acs's own key — the one the
    checked-in `install.sh` carries — an empty value counts as unset, and a value
    that is not an ssh public key line fails the build. That check decodes
    the body (acs-d7x): base64 whose blob's embedded type string is the one
    the line declares and, for a plain key, nothing but whole
    length-prefixed fields — so a truncated or mismatched paste fails the
    build rather than every user's upgrade. It stops there: a well-formed
    key that is the wrong one cannot be told from the right one at build
    time, and fails closed. What the variable means lives in
    `src/build_channel.rs`, beside the releases URL's rule, which `build.rs`
    includes as source and xtask compiles for the channel `dist` stamps: a
    build script is not a test target, so the rule sits where the tests can
    reach it and only the wiring is left in `build.rs`. Like the
    URL, that is the builder's decision rather than the environment's, so
    it carries none of the limits the runtime overrides below do.
  - **What it does not cover**: the first fetch of `install.sh` itself is
    unsigned — signing the checksums cannot fix trust on first use. The
    public key is published in the Homebrew tap, a repository of its own,
    so there is a second source to check it against. Binaries pushed to a
    *remote* are unaffected: they are streamed by the client and checked by
    the remote shell against a digest the client computed (§8), never
    fetched from GitHub.
- **What is newest** comes from the release's `SHA256SUMS`
  (`…/releases/latest/download/SHA256SUMS`): its archive names carry the
  version, and it holds the checksum the download must match — the same file
  the one-line installer reads, so the two always agree. No GitHub API call,
  so no rate limit. A named release (`acs upgrade --version X.Y.Z`, the
  installer's `ACS_VERSION`) and every archive are fetched from
  `…/releases/download/<tag>/`, where the tag is `vX.Y.Z` up to 0.18.0 and
  the bare `X.Y.Z` after it — `release::release_tag`, with the cutoff in
  `release::LAST_V_TAG` and `scripts/install.sh`'s `last_v_tag`
  (VERSIONING.md, "Tags"): acs up to 0.18.0 knows only the `v` path, so
  0.19.0 — the first release that knows both — is published under
  `v0.19.0` as well, as the release they upgrade through. `ACS_RELEASES_URL`
  points acs and the installer elsewhere (a mirror, the tests' server),
  under two limits (acs-95w): it must be `https`, because the sums travel
  with the payload and so prove only that the server agrees with itself, and
  `--allow-insecure-url` on the command line is what accepts any other
  scheme — an environment variable would be set by whoever set the URL, and
  would be worth nothing. It is ignored outright when the real and
  effective user differ, so whoever seeds the environment of a `sudo acs
  upgrade` does not thereby choose the binary it installs. The background
  update check only compares version numbers, downloading and running
  nothing, so there the scheme is not load-bearing. The default it overrides
  is itself a choice: a build with `ACS_DEFAULT_RELEASES_URL` set bakes in
  another releases URL, for a fork that publishes its own (VERSIONING.md,
  "Forking") — and the release tasks follow it, into the packaged
  `install.sh`, the Homebrew formula and the notes (acs-x57). That one is
  the builder's decision rather than the environment's, so it carries none
  of these limits — but a value that is not one https URL with a host (no
  scheme, `http://`, an empty or malformed host or port, whitespace, a query
  or fragment, credentials) fails the build, as a malformed key does, rather
  than shipping a silently unreachable update channel (acs-d7x).
- **Downloads use `curl`** (or `wget` when there is no curl, as on Alpine):
  an HTTP and TLS client of our own would cost more than the whole binary
  (§9). Either tries once (`--retry 0`, `-t 1`), so its timeout is the whole
  wait: wget's default of 20 tries would hold the 3 s update check for a
  minute against a refused connection (acs-q6ey).
- **Decisions**: a newer release installs; the same version does nothing; a
  client newer than the latest release does nothing unless `--version` asks
  for that release, which is how to downgrade. `--check` only reports.
- **Checks before replacing**: the directories it will write are probed
  first, so an unwritable one (`/usr/local/bin`) fails before any download
  with `re-run with sudo: sudo acs upgrade`; the archive must match its
  SHA-256; the new binary must run and report the expected version. It is
  copied next to the destination under a temporary name first, keeping the
  old file's mode, and **run from there** — not from the scratch directory
  under `/tmp`, which is mounted `noexec` on hardened hosts, where the
  upgrade would otherwise be impossible. Only then is it renamed over the
  destination — the path is never missing or half-written, and a running acs
  keeps its old inode. A temporary copy left by a failure is removed.
- **Layouts**: a plain file (a manual install, `ACS_INSTALL_DIR`) is replaced
  in place. A versioned install — `…/acs/<version>/acs`, as the installer and
  the remote install lay it out (§8) — gets the new version beside it, and
  the links that pointed at the running binary (the path it was run as,
  `~/.local/bin/acs`, `/usr/local/bin/acs`, `acs` on `PATH`) are repointed.
  Beside each repointed link named `acs` the relative `acscp -> acs` link
  already follows; one missing (an install from before acscp) is made by
  §8's rule, and a failure is a warning. The old version stays: clients of
  that version may still use it on this host, and `prune.rs` removes it
  once unused.
- **Homebrew**: a binary whose real path is in a keg —
  `<prefix>/Cellar/acs/<version>/bin/acs`, for `/opt/homebrew`, `/usr/local`
  or `/home/linuxbrew/.linuxbrew` — is brew's to replace, and replacing it
  behind brew's back would leave brew's records wrong. `acs upgrade` refuses
  before any download (exit 1) with `upgrade it with: brew upgrade acs`;
  `--check` still reports, naming that command (`upgrade::brewed`).
- **macOS**: a curl download carries no quarantine attribute, and the
  ad-hoc signature is part of the file, so it still verifies after the
  rename (VERIFICATION.md).
- **Remote hosts need nothing**: the upgraded client's next connection finds
  no binary of its version there and installs it (§8).
- `upgrade` is a reserved first argument, like `config` (§7.4).

### 7.6 Update check

The client looks for a newer release **at most once a week** and says so:

```text
acs: acs 0.3.0 is available (you have 0.2.0) — run: acs upgrade
```

- **Only the local client** checks, when it starts a session or `acs list`;
  `_proxy`, `_master`, `_install`, `acs config` and `acs upgrade` never do.
- **It never delays connecting.** When the last check is 7 days old (or in
  the future: the clock went back), the client records the time, starts
  `acs _update-check` in the background — detached through `sh … &`, so it
  is nobody's child — and carries on. That process fetches the latest
  `SHA256SUMS` the way `acs upgrade` does (§7.5), with curl's 3 s limit, and
  writes the version it found. A later start shows the message on stderr,
  before raw mode and outside the session stream, **once per new version**.
  For a Homebrew install (§7.5) it ends `run: brew upgrade acs`.
- **State** is `$XDG_STATE_HOME/acs/update-check` (default
  `~/.local/state/acs/update-check`): `checked=<unix time>`,
  `latest=<version>`, `shown=<version>`. It is a cache — unreadable or
  garbled means "never checked". Every read-modify-write of it holds an
  `flock` on `update-check.lock` beside it, so two clients starting
  together, or a client and the check, cannot write a stale copy back over
  each other's change. The wait for that lock is at most a second; a lock
  that cannot be had (a read-only directory, a stopped holder) is done
  without, as a cache can afford. The client writes before starting the
  check, which reads only after its fetch, before adding `latest`.
- **Silent when it cannot ask**: offline, rate-limited or no curl, nothing is
  shown and the next attempt is a week later.
- **Off** with `ACS_NO_UPDATE_CHECK=1` or `update_check: false` (§7.2). The
  test harness sets the variable, so the suite never contacts GitHub.

### 7.7 Running a command

`ssh host command` runs one command and ends: its output streams back, ssh
exits with its status (255 when ssh itself fails), and then the connection
closes. acs does the same, keeping what it adds where that still applies.

| | ssh | acs |
| --- | --- | --- |
| Form | `ssh host cmd args…` | `acs host -- cmd args…` — the `--` is needed, since a word after the host names a session |
| How it runs | the words joined with spaces, read by the login shell (`$SHELL -c`) | the same, for a one-shot command and a named session's command alike (§4.2) |
| Terminal | none unless `-t`; with `-t`, a pty | on a terminal (stdin and stdout both terminals), a **session of its own** on a pty; otherwise, or with `-T` or `-n`, a session of its own on pipes (§5.5) |
| Exit status | the command's; 255 for ssh's own failure; 255 when the command dies of a signal | the command's; 255 when the host cannot be reached; **128+n** when it dies of signal n in a session (§7) |
| After a dropped link | the command loses its terminal, or its pipes, and usually dies | redialled and resumed (§5.2), the command never knew — on a terminal and, since acs-182f, without one (§5.5) |

**On a terminal** — `acs host -- make test` — the command gets a new
numbered session (`--new`'s, §4.4) that ends with it: no menu, which would
attach a detached session and drop the command, and no `new session` note
unless `-v`, so the run reads like ssh's. Everything a session has applies:
a dropped link is resumed, Ctrl-] Ctrl-] `d` leaves the command running
(the note names the session to reattach to) and `x` ends it.
`acs host <name> -- cmd` and `acs host --new -- cmd` are the sessions they
always were, with the command read by the shell.

**Without a terminal** — `acs host -- cat log > here`,
`tar c dir | acs host -- tar x`, `acs -T host -- …` — a pty is the wrong
pipe: it turns `\n` into `\r\n`, merges stderr into stdout, edits what
stdin carries and has no end of file to pass on. So the command gets a
numbered session of its own as on a terminal, but **on pipes** (§5.5): its
stdin is acs's stdin through to end of file, its stdout and stderr are
acs's, byte for byte and apart, and acs exits with its status — what
`ssh -T host cmd` gives — and a dropped link is redialled and resumed as a
session's is, so a long `tar` survives a flaky link. No status line, no
Ctrl-L, no menu and no command keys: stdout and stdin are the command's.
Ctrl-C ends the command on the host and acs with its status; a reader that
stops (`| head`) ends it too. It runs over the transport the client
resolved — the alias and its host (§7.3), identity, the `-i`/`-p`/`-J`/
`-F`/`-o` options, acs's shared master (§3), a knock — and, being a
session, needs acs on the host, installed as for any session (§8). Until
acs-182f the client exec'd `ssh -T` here instead, which needed nothing on
the host and resumed nothing (decision 19).

| Option | ssh | acs |
| --- | --- | --- |
| `-t` | force a pty | run the command on a pty even when stdout is not a terminal (stdin must be one: the session's keys and raw mode come from it) |
| `-T` | no pty | run it on pipes, as above; last of `-t` and `-T` wins |
| `-n` | stdin from `/dev/null` | the same, and implies `-T` (a session on a pty reads its keys from stdin) |

Refused, rather than quietly doing something else: `-t`, `-T` or `-n`
without a command; `-T` or `-n` with a session name or `--new` (a named
session has a terminal); `-n` with `-t`; and `-L` without a terminal — a
forward is a terminal session's (§7.1).
ssh's `-N` (no command) and `-f` (background) have no counterpart: a
session is acs's way of keeping something running without a terminal
attached.

## 8. Installing the remote binary

The one-line installer (`scripts/install.sh`, published with every release;
README "Install") uses the same layout — `~/.local/share/acs/<version>/acs`,
or `/usr/local/lib/acs/<version>/acs` as root — so a host set up with it
serves clients of that version without an upload. It moves `~/.local/bin/acs`
(`/usr/local/bin/acs` as root) by the rule below for the remote's link
(acs-feee): made where nothing is, moved only when it is a link into the
versioned directory to an older or removed version. So `ACS_VERSION=<older>`
installs that version beside a newer one and leaves the link on the newer,
and a file or link it did not make is left alone — which matters for a script
run as `curl … | sh`, often as root. It says which it did, and where the
version it installed is. It is also what the client
suggests when `install_on_remote` is off (§7.2). Homebrew
(`brew install michel-onstein/acs/acs`, docs/VERSIONING.md) installs the same
complete release binary into its own keg, which the prelude below does not
look in: a client reaching a brewed host installs its version as usual.

Remote binaries are installed **per version**:
`~/.local/share/acs/<version>/acs`. A client always runs exactly its own
version on the remote, so different users of one account, or one user with
two laptops on different releases, never replace each other's binary. The
remote command is a short POSIX `sh` prelude with the client's version baked
in, so a missing binary is detected in the same ssh round trip:

```sh
v=0.3.1
for b in "$HOME/.local/share/acs/$v/acs" "/usr/local/lib/acs/$v/acs"; do
  [ -f "$b" ] && [ -x "$b" ] && exec "$b" _proxy main --create
done
printf '\nACS-NEED %s %s\n' "$(uname -s)" "$(uname -m)"
# the session's prelude, where install_on_remote is on: wait for the install
while IFS= read -r l; do case $l in *"ACS-INSTALL <sync>")
  IFS= read -r l; (eval "$l"); s=$?; [ $s = 0 ] || exit $s
  <the loop above again>; exit 6;; esac
done
```

The marker — `ACS-NEED` here, `ACS-READY` from the proxy — is printed after
a newline of its own, so a startup file that printed without one
(`printf foo`) cannot put it mid-line, where it would not be recognised.

- `/usr/local/lib/acs/<version>/` is an optional system-wide location an
  administrator can populate once for all users; `acs` never writes there.
  The administrator populates it **as root**, so the safety check below
  accepts a candidate owned by root as readily as one owned by the invoking
  user (acs-6w9) — without that it was a location only its own owner could
  ever use.
- After an install, `~/.local/bin/acs` is pointed (symlink created under a
  temporary name, then renamed over) at the installed version, so the remote
  can be used as a client for the next hop — but only when it is missing, or
  a link into `~/.local/share/acs/` to an **older or pruned** version. A file
  or link the user put there is left alone, and an older client never moves
  the link back from a newer version. Nothing in the protocol depends on
  that link, so failing to make it (`HOME` unset in the ssh environment,
  `~/.local/bin` a regular file or unwritable) is a warning from the
  finisher, not a failed install: the binary under
  `~/.local/share/acs/<version>/` is complete and every connection works.
- Beside an `acs` link of ours — just made, or kept on a newer version —
  the finisher also makes `~/.local/bin/acscp -> acs`, the name the same
  binary copies files under (ACSCP_DESIGN §9). It is **relative**, so
  whatever repoints `acs` moves it too; it is made only where nothing is,
  a link to the bare name `acs` is kept, and a file or other link there is
  left alone, as is any `acs` the user put there (it gets no `acscp`).
  `install.sh` makes the same link in each of its layouts, `ACS_INSTALL_DIR`
  included, and `acs upgrade` (§7.5) and the Homebrew formula
  (`bin.install_symlink`) too. A failure is a warning: `acs cp` needs no
  link.
- `acs _proxy` touches its version directory on start; versions untouched for
  30 days whose sessions have all ended are removed by the next proxy start —
  only under the user's own `~/.local/share/acs`, never in the system-wide
  `/usr/local/lib/acs`, which holds other users' versions.
- **Old versions in `/usr/local/lib/acs` are the administrator's to remove**
  (acs-1gy). acs never deletes there — a user cannot remove root's files,
  and it is not ours to decide which version another user's client still
  needs — and it does not touch those directories either, so their times
  say when they were installed, not when they were last used. A directory
  populated once per release therefore grows by one version each time until
  its owner trims it: `rm -rf /usr/local/lib/acs/<version>` as root, for any
  version no client should be on any more. Removing one is always safe. A
  session already running keeps its binary (Linux keeps a running file
  until its last process exits), and a client of that version still works:
  its prelude finds nothing at either path, prints `ACS-NEED`, and the
  client installs the version under that user's `$HOME` as on first
  contact. `ps -eo user,args | grep /usr/local/lib/acs/` shows which
  versions are attached at the moment, since the proxy is exec'd under the
  path it was found at. There is no `acs prune` command to say any of this
  at run time: pruning happens silently at a proxy start, and a message
  there would reach every user on every connection about a directory none
  of them can change.

When the client reads `ACS-NEED`, it maps the `uname` pair to a target and
installs a binary for it **on the same connection** (below, acs-6k2): the
prelude installs it, runs the candidates again, and execs the proxy, so first
contact is one ssh handshake. Protocol versions are checked in
`HELLO`; a new proxy that finds an older master tells the user to finish or
kill the session rather than guess across versions.

### 8.1 Every copy can install every remote

The rule: **any complete `acs` binary — whether it runs on macOS or Linux —
can install a complete `acs` on any supported Linux remote, with no network
access on either end and no second file.** Linux is a client platform as much
as macOS, and a host reached with `acs` can itself be the client for the next
hop.

Two kinds of build:

- **slim** — just the program. What `cargo build` produces.
- **complete** — a slim binary plus a **payload set** `P`: the slim builds for
  the remote targets, each gzip-compressed. Default remote targets are
  `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` (statically
  linked, so they run on any distribution); `armv7-unknown-linux-musleabihf`
  can be added at build time.

How `P` is attached depends on the executable format:

| Format | Attachment | Why |
| --- | --- | --- |
| ELF (Linux) | appended trailer: `[slim][P entries][index][magic + index offset]`, read back through `current_exe()` | The loader ignores bytes past the last segment, and a trailer lets an installed copy be **reassembled** on the remote from parts (below) |
| Mach-O (macOS) | linked in with `include_bytes!` in a second build stage, before signing | `codesign` refuses a file whose `__LINKEDIT` does not reach the end, so appending is not an option |

Installing on a remote whose target is `r`:

1. **`r` is my own target and I am ELF** — send my own file. It is already the
   complete binary for `r`. (Linux → Linux, same architecture.)
2. **`r` is a Linux target in `P`** — send `slim_r` from `P`, then `P` itself.
   The remote ends up with `slim_r` + `P`, byte-identical to the released
   complete binary for `r`, so it can install onward. (macOS → Linux,
   Linux x86_64 → Linux aarch64.)
3. **`r` is macOS** — macOS remotes are only installed by a macOS client of
   the same architecture copying itself; anything else gets a message to
   install by hand. macOS as a remote is rare, and carrying Mach-O payloads
   would add ~0.4 MB to every binary.

On the wire there is no decompressor inside `acs` (gzip is on every Linux,
busybox included), and **no second connection** (acs-6k2). The session's
prelude ([§8](#8-installing-the-remote-binary)) says `ACS-NEED` and then
reads its stdin a line at a time — the `read` builtin takes a pipe one byte
at a time, so it consumes nothing past the line — passing over everything
until `ACS-INSTALL <sync>`. That skips the HELLO the client sent ahead with
the dial (§5.3, acs-trw), meant for a proxy that turned out not to be there;
`<sync>` is random per dial, so no HELLO holds it by chance. The next line is
a one-line script, which the prelude `eval`s in a subshell. It is no more
trusted than the command line — both are the client's, over the one
authenticated channel — and it travels on stdin only because its lengths and
digests depend on the target `ACS-NEED` named. The client writes:

```text
\nACS-INSTALL <sync>\n<script>\n<bytes the script takes><HELLO>
```

and the script, for case 2 (case 1 takes the file straight into
`acs.new.<token>` and has no `P` step):

```sh
acs_take() { …exactly $1 bytes of stdin into $2… }; trap <rm the temp files> EXIT; set -e
umask 022; d=~/.local/share/acs/0.3.1; mkdir -p $d; chmod 755 ~/.local/share/acs $d
acs_take <n> $d/acs.gz.<token>; gzip -dc < $d/acs.gz.<token> > $d/acs.new.<token>
got=$({ sha256sum $d/acs.new.<token> || shasum -a 256 … || openssl dgst … ; } | …)
[ "$got" = <digest> ] || { rm -f $d/acs.new.<token>; exit 5; }   # BEFORE chmod
chmod 755 $d/acs.new.<token>
acs_take <m> $d/acs.blob.<token>; <the same check of P against its digest>
# check P again, append it as a trailer, rename over $d/acs, repoint ~/.local/bin/acs
$d/acs.new.<token> _install --finish --slim-sha256 <digest> --blob-sha256 <digest> \
  --payloads < $d/acs.blob.<token> >/dev/null
```

The prelude then runs its candidate loop again — every check it makes on any
connection, so an install it would not trust is refused (exit 6, and the
client says the install went through but cannot be run) — and execs the
proxy on what is left of stdin, which starts with the client's next HELLO.
The client reads `ACS-READY` on the same pipe and the session starts. A
failed step ends the connection with its status (3 no gzip, 4 nothing to
hash with, 5 a mismatch), which the client reports beside the remote's own
message; temporary files are removed on the way out.

**`acs_take` takes exactly the bytes it is told to**, because what follows
belongs to the next step and finally to the session. `head -c` is not POSIX,
and the BSD one reads through stdio, a buffer past the count. A `read(2)`
never returns more than it is asked for, and `dd bs=<still owed> count=1` is
one read — it does not fill a block on a short read unless told to — so the
loop takes what the pipe holds, up to what is owed, and `wc -c` says how far
it got. A pass that gets nothing is the end of input, and fails the install.
A pipe holds a few dozen kilobytes, so on its own that is a `dd` and a `wc`
per few dozen kilobytes — measured at 0.5–1 s for the 1.9 MB complete build
in the container, slower than the handshakes it replaced. Where `dd` knows
`iflag=fullblock` (GNU, busybox, current macOS) a probe that reads nothing
finds out, and `dd` then fills the block with reads of what is still owed,
so the first pass takes the lot; elsewhere the probe fails without reading
and the loop does the same work a read at a time.

**First contact is one handshake.** It used to be the dial that got
`ACS-NEED`, one install call for case 1 or two for case 2, and a redial:
four ssh invocations for a payload install, each a full handshake without a
master — measured over ssh to a local container (`tests/e2e_ssh.rs`'s host)
with the macOS complete build installing Linux aarch64, 0.22 s before and
0.13 s after with `ACS_CONTROL_PERSIST=0`. With acs's own master (§3, the
default) the three later calls were already channels on one connection, so
the saving there is three channel round trips and three ssh processes —
nothing measurable against a local container (0.13 s either way), a round
trip each on a real link. A new release ships after
every merge (docs/VERSIONING.md), so every host pays first contact once per
release. The upload itself still dominates on a slow link.

**The directories acs makes carry a mode of their own** (acs-iws), not
whatever the remote's umask leaves. The prelude refuses to exec a binary
whose directory is writable by group or other (§7.1, acs-08m), and a bare
`mkdir -p` under the `umask 002` that lab and appliance images still ship
makes it 0775 — so acs installed into a directory it then refused to run
from, the install reporting success and the next connection exiting 254.
The `umask 022` covers the parents `mkdir -p` creates on a fresh host
(`~/.local`, `~/.local/share`); the `chmod` sets the two directories acs
owns, which also heals one an earlier version left group-writable. Neither
touches `$HOME`, `~/.local` or `~/.local/share` where they already exist:
acs did not make them, and the prelude does not look at them. The binary's
own mode is set past the umask already (acs-28b).

**A symlinked candidate is judged by the file it points at** (acs-gov). The
check above read the candidate's mode with `ls -ldn`, without `-L`, so on a
symlink it read the *link*. A link's own mode is `lrwxrwxrwx` on Linux,
which matches the other-writable pattern, so a symlinked binary was always
refused and told the user about permissions that were not the problem; on
macOS it is `lrwxr-xr-x`, so it passed and the target's mode and owner were
never looked at at all — exactly the hole acs-08m closes for a real file.
The prelude now walks the chain itself and requires that **every directory
it passes through** — the one holding each link and the one holding the
final file — and the final file are owned acceptably (next paragraph) and
closed to group and other. Following the link says what is executed; the
directories say who
can change what is executed, and write access to a directory, not to a link,
is what lets someone repoint it. A link's own mode is therefore never
judged. What is accepted, unchanged from acs-08m: ancestors above those
immediate directories are not examined, so a host that lets others write
`$HOME` or `~/.local/share` is out of reach of this check. A dangling link
or a loop fails `[ -x ]` and is passed over in silence, as a missing binary
is; a chain longer than 16 links, or a host with no `readlink`, is refused
and falls back to installing a real file. `readlink` reached POSIX only in
2024, but it is in busybox, toybox, coreutils and the BSDs, and it is
consulted only for a candidate that *is* a symlink — which no acs install
produces, so the ordinary path depends on nothing new.

**An acceptable owner is you or root** (acs-6w9). acs-08m wrote the rule as
"owned by the invoking user", which made the second candidate unusable by
construction: `/usr/local/lib/acs/<version>/acs` exists so an administrator
can populate it once for everybody, an administrator populates it as root,
and every non-root user then refused it and installed a per-user copy — a
documented location that only its own owner could ever use. Root already
owns the machine, the sshd that authenticated the session and every binary
on `PATH`, so a file root owns, in a directory root owns, neither of them
writable by group or other, is not a weaker guarantee than one of the user's
own. The widening is only of the *owner*: every other part of the check is
as it was, and the file and the directory holding it are judged by the same
rule, so a root-owned file in a world- or group-writable directory is still
refused — the directory is what lets somebody substitute the file — as is a
file or directory owned by any third uid. The rule is the same for both
candidates rather than special-cased to the system path: it is one sentence
instead of two, and a root-owned file under `$HOME` (an appliance image that
bakes one in) is not a thing root needed permission from this check to
place.

**A candidate must be a regular file** (acs-6w9). `[ -x ]` is true of a
directory, so a directory with mode 755 at a candidate path was `exec`'d:
`sh` exits 126 and the loop never reaches its closing `printf`, so the
client saw a silent failure where it should have seen `ACS-NEED`. The loop
tests `[ -f ]` as well, which makes such a path simply absent — the same
treatment a dangling link already got.

**Every variable the prelude uses is `acs_`-prefixed** (acs-6w9). It worked
in `u`, `b`, `p`, `n`, `t` and `w`, and an *exported* variable of any of
those names would have reached the acs it execs, and the user's shell behind
it, with the prelude's value instead of the user's.

**The shell does the checking, not the uploaded binary** (acs-4km). The
digest used to be verified by `_install --finish` itself, which hashes its
own `current_exe()` — no check at all, since a substituted binary simply
skips it and prints the `ok` line that is all the client looks for. Anyone
who could replace the file between the `cat` and the `exec` — a second
person on a shared account, a remote whose `$HOME` others can write, a
compromised sshd — had their code run as the user, and then installed at the
path every later connection execs. A host with none of `sha256sum`, `shasum`
or `openssl` refuses the install rather than running something unchecked.
The payload trailer is checked against its own digest too: parsing it only
says it is well formed, not that it is ours.

Case 1 has no `P` step: the file sent is already complete, and the script
takes it straight into `acs.new.<token>`. `<token>` is random per install,
so two clients installing the same version at once — each on its own
connection — write separate files, and the final atomic rename puts
identical content in place either way. A version's
binary is never replaced by different content, so running masters are never
affected by someone else's install.

**Size** (measured with `cargo xtask dist`, release profile):

| Target | Slim | Complete |
| --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1188 KB | 2.38 MB |
| `aarch64-unknown-linux-musl` | 1052 KB | 2.25 MB |
| `aarch64-apple-darwin` | 874 KB | 2.07 MB |
| `x86_64-apple-darwin` | 977 KB | 2.19 MB |

The payload set (both Linux builds, gzip'd) is 1194 KB. Measured 2026-11-26
with the copy (`src/cp`, below), port knocking
([KNOCK_DESIGN.md](KNOCK_DESIGN.md), trimmed: below), commands on pipes
(§5.5, below) and the fixes of 0.24.0 (trimmed: below) in release builds. The
budget `cargo xtask dist` enforces is slim ≤ 1.21 MB and complete ≤ 2.42 MB
(goal 2). `cargo xtask size` checks the Linux builds against it with
`dist`'s own code, in the gate and in the version bump before anything is
tagged (acs-i3vj; VERSIONING, "The size check"). It was raised from 1 MB / 2 MB when x86_64 Linux passed them,
from 1.2 MB / 2.4 MB for tunnel_via's fix after 0.25.0 (decision 24),
from 1.18 MB / 2.36 MB for the fixes of 0.24.0 (decision 23),
from 1.15 MB / 2.3 MB for port knocking (decision 20), and
from 1.1 MB / 2.1 MB to make room for the copy (acs-hofu.9): built into a
release at that same commit, the copy's phase 1 took x86_64 Linux to 1110 KB
slim and 2.22 MB complete — 64 KB and 125 KB more, since the complete build
carries it again in both Linux payloads — past both old limits with only
the local copy written.

**The copy's cost** (acs-hofu.10), measured the same way — `cargo xtask
dist` with the `cfg(debug_assertions)` gates on `src/cp` in `src/lib.rs`
lifted for the measurement only — against the release without the copy:

| Target | Slim, at 792c178 | Slim, trimmed | Complete, at 792c178 | Complete, trimmed |
| --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | +63,984 B | +49,960 B | +124,875 B | +99,661 B |
| `aarch64-unknown-linux-musl` | +50,488 B | +42,096 B | — | +91,797 B |
| `aarch64-apple-darwin` | +50,016 B | +33,472 B | — | +82,576 B |
| `x86_64-apple-darwin` | +57,704 B | +45,392 B | — | +91,200 B |

So phase 1 fitted the 50 KB (50,000 B) of x86_64 slim that ACSCP_DESIGN
decision 13 then budgeted for the whole copy role, with 40 B to spare, and
phase 2 (`acs _cp`, the dial, the install) had none left; the maintainer has
since raised the figure to 100 KB (decision 13 here). The macOS sizes move
in whole pages, so a change there shows only once it crosses one.

Where the x86_64 bytes go, by `nm --size-sort` on an unstripped build
diffed against the release without the copy: about 37 KB of code, then the
unwind tables (`.eh_frame`, about 8 KB: an entry per function), strings
(the usage text, the messages: about 4 KB) and relocations. Of the code,
the command line and the local copy's set-up are 6.5 KB (all inlined into
`run`), the protocol loop with the message decoder inlined 5 KB, the
receiver's message handling 5 KB, the sender 3.5 KB, the walk 2.4 KB, the
receiver's id map (`hashbrown` and its random keys) 3 KB, the progress meter
2 KB, `scp`'s remote-argument split 1.4 KB and the receiver's thread 1 KB.
The trims, each without a change of behaviour, by what each step saved:

- **Float formatting**, 2,960 B: the meter's sizes and rate and the `-v`
  summary's seconds were `f64`s printed with `{:.1}`, which brought the
  `f64` formatter in beside the `f32` one the client uses. They are integer
  arithmetic now, rounding as the float did; a test compares the two.
- **One protocol loop**, 1,352 B with a first go at the sort: `drive` took
  `impl Endpoint`, a copy for each end; it takes `dyn Endpoint`.
- **No second sort, one map, no `Result` collect**, 6,744 B together: a
  directory's names were sorted as `OsString`s, a sort of their own; they
  are sorted as `String` keys — each byte one `char` of the same value, so
  the order is still the bytes' — sharing the binary's `Vec<String>` sort.
  The receiver kept its open parts and its refused ids in a `HashMap` and a
  `HashSet`, two copies of the table code; it is one map of `Option`s. The
  arguments are collected with a loop.
- **A `Vec` for the window, a byte scan for the errno**, 2,376 B: the
  sender's window was a `VecDeque`, a ring buffer of its own; it is a
  `Vec`, its front taken once per file. An I/O error's `(os error N)` was
  found with a substring searcher; it is found from the last `(`.
- **Smaller still**, 592 B: reports go through one `note_on(what, why)`
  rather than a `format!` at each place that reports, the last `(` is found
  by a byte scan rather than a `char` searcher, and the tenths print their
  unit themselves.

**Phase 2** (acs-hofu.3: `acs _cp`, the dial, the install on the same
connection) measured the same way at f0299a0 plus the change — the gates
lifted for the measurement only — against the same tree with them in place:

| Target | Slim, release | Slim, with the copy | Copy role | Complete, release | Complete, with the copy | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,046,248 B | 1,103,088 B | +56,840 B | 2,097,787 B | 2,212,459 B | +114,672 B |
| `aarch64-unknown-linux-musl` | 931,824 B | 980,320 B | +48,496 B | 1,983,363 B | 2,089,691 B | +106,328 B |
| `aarch64-apple-darwin` | 774,032 B | 824,064 B | +50,032 B | 1,836,640 B | 1,919,264 B | +82,624 B |
| `x86_64-apple-darwin` | 853,184 B | 902,720 B | +49,536 B | 1,920,992 B | 2,028,752 B | +107,760 B |

Every build is inside the budget. The whole copy role is 56,840 B of
x86_64 slim — phase 2 costs about 6,900 B over phase 1's 49,960 B — which
was past the 50,000 B decision 13 then gave it (acs-hofu.11), so the copy
stayed out of release builds behind `cfg(debug_assertions)` until the
maintainer set the copy's budget at 100 KB (decision 13 here, 2026-10-28).
With the gates removed (acs-hofu.3), `cargo xtask dist` measures the
release builds at the "with the copy" figures above (the complete Linux
builds within 2 B of them), leaving about
43 KB of the copy's 100 KB for phase 3 and later. By `nm` on
unstripped builds, the new code is the copy's dial (`cp::over_ssh`, 2.3 KB),
`acs _cp` itself (inlined into `run`), and the session's install step,
which is now one function called from two places (`ready_or_install`,
6.2 KB) where it was inlined into the session alone — the session's side
shrank by about as much, so the release build without the copy is only
288 B larger than at 792c178 while the step shows in the copy's figure; the
weekly update check and the version
directory's touch are outlined the same way, now that each has two callers
(1.6 KB and 0.8 KB).

**Phase 3** (acs-hofu.4: resume from the part, `HAVE`/`RESTART`, the
copy's liveness and its redial loop) measured with `cargo xtask dist`
against 6367dfb, the release with phase 4's `acscp` link and without
phase 3; the copy role is phase 2's figure above plus the phase:

| Target | Slim | Phase 3 | Copy role | Complete | Phase 3 | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,119,904 B | +15,472 B | 72,312 B | 2,245,659 B | +30,698 B | 145,370 B |
| `aarch64-unknown-linux-musl` | 993,872 B | +12,480 B | 60,976 B | 2,119,627 B | +27,706 B | 134,034 B |
| `aarch64-apple-darwin` | 824,192 B | +112 B | 50,144 B | 1,952,208 B | +16,528 B | 99,152 B |
| `x86_64-apple-darwin` | 915,072 B | +12,344 B | 61,880 B | 2,057,712 B | +28,960 B | 136,720 B |

The copy role is now 72,312 B of the 100 KB decision 13 gives it on
x86_64 slim, leaving about 27.7 KB for phases 5 and 6; every build is
inside the overall budget (30 KB of slim room and 54 KB of complete room
on x86_64 Linux). The aarch64 macOS slim build moves in whole pages, so its
+112 B is where a page boundary fell, not what the phase costs. Nothing new
is linked for the hashing: the SHA-256 is the one the install already
verifies with, and the backoff, liveness and network watcher are the
session's.

**The part's lock** (acs-hofu.13: one writer per part, decision 14),
measured with `cargo xtask dist` against 0407ab5, the release with phase 3:

| Target | Slim | Lock | Copy role | Complete | Lock | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,122,472 B | +2,568 B | 74,880 B | 2,251,187 B | +5,528 B | 150,898 B |
| `aarch64-unknown-linux-musl` | 996,456 B | +2,584 B | 63,560 B | 2,125,171 B | +5,544 B | 139,578 B |
| `aarch64-apple-darwin` | 840,720 B | +16,528 B | 66,672 B | 1,952,240 B | +32 B | 99,184 B |
| `x86_64-apple-darwin` | 919,184 B | +4,112 B | 65,992 B | 2,061,856 B | +4,144 B | 140,864 B |

The copy role is now 74,880 B of x86_64 slim's 100 KB, leaving about
25.1 KB for phases 5 and 6, with 27.5 KB of slim room and 48.8 KB of
complete room left on x86_64 Linux. The macOS figures are whole pages
again: aarch64's +16,528 B is the page phase 3's +112 B fell short of.

**Phase 5a** (acs-hofu.6: copies between two hosts, relayed through the
client, decision 15), measured with `cargo xtask dist` against b40b749, the
release with the part's lock:

| Target | Slim | Relay | Copy role | Complete | Relay | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,131,816 B | +9,344 B | 84,224 B | 2,269,272 B | +18,085 B | 168,983 B |
| `aarch64-unknown-linux-musl` | 1,003,688 B | +7,232 B | 70,792 B | 2,141,144 B | +15,973 B | 155,551 B |
| `aarch64-apple-darwin` | 840,768 B | +48 B | 66,720 B | 1,968,688 B | +16,448 B | 115,632 B |
| `x86_64-apple-darwin` | 927,424 B | +8,240 B | 74,232 B | 2,078,416 B | +20,560 B | 161,424 B |

The copy role is now 84,224 B of x86_64 slim's 100 KB, leaving about
15.8 KB for remote wildcards (phase 5b) and phase 6, with 18.2 KB of slim
room and 30.7 KB of complete room left on x86_64 Linux. By `nm`, the relay
is its frame pass (1.6 KB), the dial and set-up of each end (0.7 KB), and
the splice loop and the grouping of sources by host, inlined into the
copy's `main`; the meter's headers are a list rather than a map, since a
window holds 64 at most, which kept a second `HashMap` instance out
(1.2 KB). aarch64 macOS moves in whole pages again.

**Phase 5b** (acs-hofu.7: remote wildcards, decision 16), measured with
`cargo xtask dist` against 803f645, the release with the relay:

| Target | Slim | Wildcards | Copy role | Complete | Wildcards | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,137,144 B | +5,328 B | 89,552 B | 2,280,028 B | +10,756 B | 179,739 B |
| `aarch64-unknown-linux-musl` | 1,008,184 B | +4,496 B | 75,288 B | 2,151,068 B | +9,924 B | 165,475 B |
| `aarch64-apple-darwin` | 840,800 B | +32 B | 66,752 B | 1,985,136 B | +16,448 B | 132,080 B |
| `x86_64-apple-darwin` | 931,536 B | +4,112 B | 78,344 B | 2,090,816 B | +12,400 B | 173,824 B |

The copy role is now 89,552 B of x86_64 slim's 100 KB, leaving about
10.4 KB for phase 6, with 12.9 KB of slim room and 20.0 KB of complete
room left on x86_64 Linux. The matcher is hand-written — `*`, `?`,
`[...]` and `\` over one path component, with `*`'s backtracking kept to
one saved position — rather than a crate; the rest is the component walk
that expands a pattern on the far end, which reuses the walk's byte-order
sort. aarch64 macOS moves in whole pages again.

**Mixed sources and several-host downloads** (acs-hofu.14, decision 17),
measured with `cargo xtask dist` against 17e14e8, the release with remote
wildcards:

| Target | Slim | Mixed | Copy role | Complete | Mixed | Copy role |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,135,368 B | −1,776 B | 87,776 B | 2,277,550 B | −2,478 B | 177,261 B |
| `aarch64-unknown-linux-musl` | 1,008,600 B | +416 B | 75,704 B | 2,150,782 B | −286 B | 165,189 B |
| `aarch64-apple-darwin` | 840,816 B | +16 B | 66,768 B | 1,985,168 B | +32 B | 132,112 B |
| `x86_64-apple-darwin` | 931,528 B | −8 B | 78,336 B | 2,090,816 B | 0 B | 173,824 B |

The copy role is now 87,776 B of x86_64 slim's 100 KB, leaving about
12.2 KB for phase 6, with 14.6 KB of slim room and 22.5 KB of complete
room left on x86_64 Linux. Nothing new is linked: the copy runs the
download, the relay, the local copy and the upload it already had, in
turn, and the grouping of sources by host that the relay had inlined is
one function now, called by the download as well — which is what made
x86_64 smaller, not larger.

**Port knocking** (KNOCK_DESIGN, acs-8l1v; trimmed and budgeted by
acs-fode, decision 20), measured with `cargo xtask dist` against 85a590e,
the 0.21.0 release without it, at 85748e8 (the knock's steps 2–5 built)
and after the trims:

| Target | 0.21.0 slim | Slim, at 85748e8 | Slim, trimmed | Knock | 0.21.0 complete | Complete, at 85748e8 | Complete, trimmed | Knock |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,143,208 B | 1,177,552 B | 1,172,624 B | +29,416 B | 2,293,841 B | 2,360,963 B | 2,351,876 B | +58,035 B |
| `aarch64-unknown-linux-musl` | 1,016,152 B | 1,043,704 B | 1,039,960 B | +23,808 B | 2,166,785 B | 2,227,115 B | 2,219,212 B | +52,427 B |
| `aarch64-apple-darwin` | 857,376 B | 874,112 B | 874,080 B | +16,704 B | 2,001,616 B | 2,051,088 B | 2,051,056 B | +49,440 B |
| `x86_64-apple-darwin` | 939,752 B | 972,680 B | 968,568 B | +28,816 B | 2,103,216 B | 2,173,568 B | 2,157,024 B | +53,808 B |

KNOCK_DESIGN goal 6 expected under 10 KB of x86_64 slim; it measured
34,344 B before the trims and 29,416 B after. Steps 2 and 3 (the parser
and the configuration, with the sender still unlinked) were +15,232 B;
step 4, the dial's knock, +14,992 B more, of which about 2.9 KB was the
watch on ssh's stderr behind the hint; step 5 (`acs config`) +4,120 B.
By `nm` on unstripped builds, about 27 KB of the cost is code — the dial's
knock with the sender, reuse table and `-v` lines inlined (4.3 KB), the
file's `knock` key (1.7 KB) and its share of `Config::apply` (1.6 KB), the
`--knock` parsing in `acs`, `acscp` and `acs config` (about 3 KB), the
alias resolution and the dial — and about 4 KB more unwind tables. The
trims, each without a change of behaviour, by what each saved of x86_64
slim:

- **The stderr watch**, 1,592 B: its thread signalled through an
  `Arc<AtomicBool>` and a `()` channel, a channel instance of its own; it
  sets two bits of one `AtomicU8`, which the dial polls for at most 100 ms
  as `Link::eof` polls ssh, and looks for ssh's words in the bytes rather
  than a lossy string. (A `bool` channel, the one the TCP probe already
  links, grew the build by 1,048 B: its inlining moved.)
- **One key setter**, 1,632 B: `--knock`'s `/delay=`, `/wait=` and
  `/host=` and the file mapping's keys go through `Knock::set`; the knock
  keys are one string rather than a list joined at each message; and
  `Knock::new` no longer checks the delay and wait a second time, as
  `parse_delay` and `parse_wait` already bound them where they are read.
- **The UDP knock through the TCP knock's socket calls**, 616 B: one
  `socket`, then `connect` or an empty `sendto`, rather than std's
  `UdpSocket` beside it.
- **No `Node` clone**, 688 B: `acs config` moves a lone sequence out of
  the mapping it built rather than cloning it, the only `Node` clone in the
  binary.
- **Fewer `format!`s**, 400 B: the `-v` lines are written into one string
  and handed to the log as made, the sender's errors are formatted once,
  and `--knock`/`ACS_KNOCK` share one parse call.

Not cut: the hint's watch itself (a thread copying ssh's stderr, about
1.3 KB), since without it the hint would follow any exit 255, an
authentication failure included; the `-v` lines; the proxy refusal and the
`Refusal` type that tells it from an unreachable host (a few hundred
bytes); and the reuse table, which compares whole sequences rather than a
hash of them. With the trims the budget was raised to 1.18 MB / 2.36 MB
(decision 20), leaving 7,376 B of slim room and 8,124 B of complete room
on x86_64 Linux.

**Commands on pipes** (§5.5, acs-182f, decision 21), measured with
`cargo xtask dist` against 3a08859, the `main` it was built on:

| Target | Slim before | Slim after | Change | Complete before | Complete after | Change |
| --- | --- | --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,175,776 B | 1,173,544 B | −2,232 B | 2,357,144 B | 2,353,483 B | −3,661 B |
| `aarch64-unknown-linux-musl` | 1,042,168 B | 1,039,200 B | −2,968 B | 2,223,536 B | 2,219,139 B | −4,397 B |
| `aarch64-apple-darwin` | 874,192 B | 874,128 B | −64 B | 2,051,168 B | 2,051,104 B | −64 B |
| `x86_64-apple-darwin` | 972,736 B | 964,496 B | −8,240 B | 2,169,504 B | 2,161,184 B | −8,320 B |

The feature itself is about 4.1 KB of x86_64 slim (1,179,920 B with it and
nothing else, 80 B under the slim budget and 4,955 B over the complete
one): the master's pipes and records, the client's record splitter, ACKs and
end of input, and the guards that keep the status line, raw mode and the
offline wait's reads off the streams — less the `ssh -T` exec it replaces.
It fits because of one trim, 6,376 B of x86_64 slim: the session client's
`-v` note for an unexpected frame and `acs list`'s "unexpected" reply
printed the frame with `{:?}`, and those two were the only runtime users of
the derived `Debug` of `Msg` and everything in it; they name the frame with
`Msg::kind` now, which acs-1cco added for the master because a DATA's
`Debug` runs to megabytes. That leaves 6,456 B of slim room and 6,517 B of
complete room on x86_64 Linux.

**Piped sessions marked in the menu and `acs list`** (§4.4, acs-km7x),
against e2575da: +872 B slim and +1,616 B complete on x86_64 Linux
(1,174,416 B and 2,355,099 B), +744 B and +1,488 B on aarch64 Linux,
+0 B and +16 B on aarch64 macOS, and +4,096 B and +4,128 B on x86_64 macOS
(a page boundary). That leaves 5,584 B of slim room and 4,901 B of complete
room on x86_64 Linux.

**A bound on a piped command nobody comes back for** (§5.5, acs-f1sp,
decision 22), against 043f93d: +248 B slim and +664 B complete on x86_64
Linux (1,174,664 B and 2,355,763 B); aarch64 Linux is 1,040,768 B and
2,221,867 B, aarch64 macOS 874,144 B and 2,051,120 B, x86_64 macOS
968,592 B and 2,165,312 B. That leaves 5,336 B of slim room and 4,237 B of
complete room on x86_64 Linux.

**The fixes of 0.24.0** (decision 23): the 36 fixes between 0.23.0 and
0.24.0 — locks on the configuration and update-check files, durable
renames, the socket directory's symlink walk, the copy receiver's part
locks and more — took x86_64 Linux to 1,192,856 B slim and 2,392,626 B
complete, past the 1.18 MB / 2.36 MB budget, so `cargo xtask dist` failed
and 0.24.0 was tagged but never published. By `nm --size-sort` on
unstripped builds of the two tags, the growth is about 14.5 KB of code,
2.3 KB of unwind tables and 0.6 KB of strings, spread over the fixes rather
than one large piece. Trimmed first, each cut measured on x86_64 Linux slim
and without a change of behaviour:

- **No sort of descriptors**, 4,184 B: `close_range_except` sorted the
  descriptors to keep with `sort_unstable`, the binary's only sort of
  `RawFd`s, which brought in a whole quicksort, heapsort and pivot
  selection. It now finds the lowest kept descriptor above each gap with a
  scan; the list is a handful of numbers. Its test keeps descriptors out of
  order, repeated and with a standard one among them.
- **One owner helper, a `Vec` for the walk**, 672 B: the socket
  directory's two refusals that name a user (`alice (uid 501)`) share one
  function, and the symlink walk keeps its names to look up on a `Vec` used
  as a stack rather than a `VecDeque`, which nothing else in the binary
  used.

Not cut: the code each fix added. What else turned up was under 300 B a
cut — `print_out` taking `format_args!` rather than a `String` saved
128 B — and was left. Then the budget was **raised to slim ≤ 1.2 MB and
complete ≤ 2.4 MB**:

| Target | Slim, 0.24.0 | Slim, trimmed | Complete, 0.24.0 | Complete, trimmed |
| --- | --- | --- | --- | --- |
| `x86_64-unknown-linux-musl` | 1,192,856 B | 1,188,000 B | 2,392,626 B | 2,382,097 B |
| `aarch64-unknown-linux-musl` | 1,056,328 B | 1,052,096 B | 2,256,098 B | 2,246,193 B |
| `aarch64-apple-darwin` | 874,336 B | 874,320 B | 2,084,160 B | 2,067,728 B |
| `x86_64-apple-darwin` | 976,960 B | 976,960 B | 2,194,384 B | 2,190,256 B |

That leaves 12,000 B of slim room and 17,903 B of complete room on x86_64
Linux.

**Build** is `cargo xtask dist`: (1) build slim for every target with
`cargo-zigbuild`; (2) gzip them into `P`; (3) complete the Linux builds by
appending the trailer and the macOS builds by rebuilding with
`--features embed-payloads`, then signing. A plain `cargo build` binary is
slim: it can still self-copy (case 1) and says `cargo xtask dist` is needed
for anything else.

It finally writes `dist/source.stamp`, the hash `scripts/source_stamp.sh`
takes over the sources it built from (`Cargo.toml`, `Cargo.lock`, `build.rs`,
`src/`, `xtask/`). `scripts/e2e_ssh.sh --no-build` recomputes it and refuses
to reuse `dist/` when it differs: a red end-to-end run from a binary two edits
old reads exactly like a real one, and the edits that cause it are usually
uncommitted, so a revision alone would not see them (acs-gb4). The stamp is
written into the directory the run wipes and refills, last, so it cannot
outlive the binaries it describes; `--allow-stale-dist` overrides it, and is
a usage error without `--no-build`, where it would do nothing.

Beside it goes `dist/channel.stamp`: the releases URL and release key the
binaries were built for. `cargo xtask package` refuses a `dist/` whose
channel is not its own, so a fork's binaries cannot be packaged beside acs's
installer and notes or the other way round (acs-u3qn, docs/VERSIONING.md
"Forking"). It is a file of its own because it says nothing about which
tree the binaries are from.

The refusal is about *reusing* binaries whose provenance is wrong, so it does
not cover a checkout with no `dist/` at all — a fresh worktree, which is where
nearly all work here happens. There `--no-build` builds once and says so
(acs-0pr). What the stamp cannot see is *which* targets were built: a `dist/`
built with `--targets` that leaves this host out is this tree's, and the run
therefore checks the client binary it is about to drive exists, naming it
rather than failing later inside the harness. `--targets` itself takes only
the four targets acs releases, each once, and refuses anything else before a
build starts, so a mistyped triple cannot leave a `dist/` silently a platform
short (acs-u3qn).

## 9. Implementation

- **Crates, chosen for size**: only `libc` (termios, pty, poll, signals,
  `flock`, peer credentials — wrapped in `sys.rs`) and `lexopt` for arguments
  (clap adds hundreds of KB); hand-written frame codec; no compression crate
  (the remote's `gzip` unpacks payloads, §8.1); an in-crate SHA-256 for the
  install digest; a hand-written parser for the YAML subset of the
  configuration file (§7.2). **No async runtime**: the single-threaded poll
  loops do not need tokio.
- **Build-time checks cost the binary nothing**: what `ACS_DEFAULT_RELEASES_URL`
  and `ACS_DEFAULT_RELEASE_KEY` may be (§7.5) is `src/build_channel.rs`, run
  by `build.rs` and xtask and compiled into the crate only for its tests. Its
  URL check is not a URL parser — scheme, host, port, nothing a URL cannot
  hold — and its key check decodes as far as the blob's fields and embedded
  type and no further (acs-d7x): proving a key is a valid curve point or
  modulus would need the crypto acs leaves to `ssh-keygen`, and a key that is
  well-formed but wrong fails closed anyway. The base64 decoder is
  hand-written rather than a crate, the build script sharing no
  dependencies.
- **Profile**: `opt-level = "z"`, `lto = true`, `codegen-units = 1`,
  `panic = "abort"`, `strip = true`.
- **Targets**: `aarch64-apple-darwin` (local, installed), `x86_64-apple-darwin`,
  `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` via
  `cargo-zigbuild` (not installed yet; the installed
  `aarch64-unknown-linux-gnu` target would produce a glibc-linked binary, which
  is not what a copy-anywhere remote needs).
- **Layout** (single crate plus `xtask`):

```text
src/
  lib.rs        role dispatch (client | cp | _proxy | _master | _cp | _install), --version
  cli.rs        dsh-compatible arguments, ssh option passthrough
  client.rs     dial, handshake, session loop, detach/exit, messages
  reconnect.rs  liveness, backoff, offline status line, takeover prompt
  keys.rs       Ctrl-] Ctrl-] command-key detector
  modes.rs      passive terminal-mode observer and resets
  netwatch.rs   network-change watcher: a PF_ROUTE / NETLINK_ROUTE hint,
                then the machine's own networks to say whether it changed
  tty.rs        raw mode and emergency restore
  proto.rs      frames, messages, ACS-READY / ACS-NEED markers
  resume.rs     output ring, input ack tracking
  ssh.rs        ssh argv builder, remote prelude, quoting
  session.rs    session names, per-uid socket directory, locks
  proxy.rs      acs _proxy: connect-or-spawn, relay, --list
  master.rs     acs _master: pty, child, ring, protocol
  list.rs       `acs list` table, for one host or every alias in parallel
  pick.rs       plain acs <host>: list, then create or run the menu
  menu.rs       the session menu: keys to choices, and its screen
  config.rs     configuration files: locations, merging, validation
  config_cmd.rs acs config: show, get/set/unset, host list/add/remove
  release.rs    published releases: SHA256SUMS, versions, curl downloads
  upgrade.rs    acs upgrade: replace this binary with a newer release
  update_check.rs  weekly check for a newer release (_update-check)
  alias.rs      host aliases: ping check and fallback hosts
  netmatch.rs   the machine's and the configured networks, and a host's
                addresses, for locality (§7.3)
  yaml.rs       the YAML subset those files use, parsed and written back
  install.rs    remote self-install and _install --finish
  layout.rs     where acs is installed: the version and link directories
  payload.rs    payload set format, ELF trailer, Mach-O embed
  prune.rs      pruning of unused remote versions
  sha256.rs     SHA-256, of a buffer or streamed from a file
  build_channel.rs  what a build's releases URL and release key may be
                (build.rs and xtask; tests only in the crate)
  signature.rs  the release key, and ssh-keygen -Y over a release's SHA256SUMS
  sys.rs        libc wrappers
  cp/           the copy role, acscp / acs cp / acs _cp (ACSCP_DESIGN §10.2)
    mod.rs      entry point, the dial and redial (over_ssh), the parts a
                mixed copy runs in
    cli.rs      scp's command line: sources, target, ssh options
    proto.rs    the copy's messages, their codec, the name checks
    sender.rs   walk the sources, send headers ahead of their data
    receiver.rs place files through .<name>.acscp-part, resume, the
                part's flock
    walk.rs     the source checks and the directory walk
    glob.rs     remote wildcards, expanded by acs _cp
    relay.rs    a copy between two hosts, spliced through this machine
    remote.rs   acs _cp: the far end's HELLO, paths, version touch
    progress.rs the progress meter and the end-of-copy summary
xtask/          cargo xtask dist
tests/          integration tests (tests/common: fake remote, pty runner)
scripts/        verify.sh, test_linux.sh, e2e_ssh.sh, source_stamp.sh
```

### 9.1 Testing

- **Unit**: frame codec round-trips and truncation; ring buffer offsets and
  wrap-around; the command-key detector as a table of `(bytes, timings) →
  (forwarded bytes, action)` over an injected clock, covering all three
  encodings, split reads, key release events and bracketed paste; the mode
  observer on sequences split at every byte boundary; the ssh argv builder
  (session calls put the transport options first; the user's
  `-i`/`-p`/`-J`/`-F`/`-o` follow in order and are identical for session
  and `acs list` calls).
- **Integration** (no ssh): `--transport-cmd` makes the client exec
  `acs _proxy …` locally instead of `ssh host acs _proxy …`. Tests start a
  session running a deterministic producer, kill the transport mid-stream,
  and assert that the bytes on the client's stdout are identical to the
  producer's output — lossless resume as a byte-for-byte equality check.
  Plus: detach and re-attach, `x` killing the child's process group, takeover,
  a stale socket, two concurrent creates racing on the lock, and a gap after
  ring overflow. A remote that says nothing at all until the client has
  written its first byte stands in for the handshake's order (§3): a client
  that waited for the marker before greeting would deadlock there, so the
  test needs no clock.
- **Multi-user** (integration, needs a second test uid or root in CI):
  a squatted or symlinked socket directory is refused; a peer with another
  uid is disconnected; same-identity takeover is silent and cross-identity
  takeover returns `BUSY` until `force`; two versions installed side by side
  each serve their own clients; concurrent same-version installs converge.
- **The deadline** (acs-hsw, decision 11): every helper wait gives up after
  `testutil::T`, 30 s. Tests prove that only one thing can have happened by
  waiting at most `T` against a timer that outlasts it — master liveness,
  `reachability_timeout` and silenced host at `testutil::OUTLAST_ONE_WAIT`
  (twice `T`), backoff and dial/redial timeouts at `OUTLAST_TWO_WAITS` (four
  times `T`). Those are derived from `T` (acs-3sk9), so moving it is one
  edit, and a unit test holds the relation between them. **The suite is
  not expected to pass under sustained I/O starvation.** Measured under 6
  `dd` and 10 fork/exec loops (acs-2dc), the reds left are the dial starved
  of I/O — a wait for the program's first byte, `new session` or a ping — in
  `tests/client.rs`,
  `tests/menu.rs`, `host_aliases`, `alias`'s ping backstop and
  `a_redial_into_a_silent_host_returns_to_the_backoff`; the same load with
  no I/O pressure, at a load average of 20, was 850 of 850 green. Such a
  red, taken beside heavy I/O such as a docker build, is re-run alone
  before it is read, and is not filed as a flake of its own; a red that
  reproduces on an idle machine is a bug, whatever it looked like under
  load (acs-br2 was an ordering bug that starvation only exposed).
- **Manual matrix**: vim (tag jump, mouse), Claude Code, htop, `less`, OSC 52
  copy, kitty-protocol TUIs, over a link broken with `pfctl` or by switching
  Wi-Fi.

## 10. Migration

`acs` uses its own socket directory and does not touch `/tmp/*.dtach`, so both
run side by side. Once it has been in use for a while, `dsh` becomes
`alias dsh=acs` and the function and the dtach dependency are deleted.

## 11. Implementation plan

Tracked as beads (`br`) under the epic **"acs v1: single-binary persistent ssh
sessions"** — `br show` on it, or `bv --robot-plan`, gives the live state.
Every bead carries its DESIGN section references and acceptance tests.
Blocking order:

```mermaid
flowchart TD
    S1[Scaffold crate] --> P1[Frame codec]
    S1 --> P2[Resume buffers]
    S1 --> P3[Command-key detector]
    S1 --> P4[Mode observer]
    S1 --> P5[Names + socket dir]
    S1 --> P6[ssh builder + prelude]
    S1 --> P7[CLI parsing]
    S1 --> C1[Client tty]
    S1 --> I1[Payload set]
    P1 & P5 --> M1[Master lifecycle]
    M1 & P1 & P2 --> M2[Master protocol]
    P1 & P5 & M1 --> X1[Proxy]
    M2 & X1 --> X2["acs list"]
    X1 & M2 & P6 --> T1[Test harness]
    T1 & C1 & P3 & P4 & P6 & P7 --> C2[Client session]
    C2 & P2 --> C3[Reconnect + resume]
    C3 --> C4[Redial on network change]
    C2 & M2 --> U1[Shared-account identity]
    U1 & P5 --> U2[Multi-user container tests]
    I1 & C2 & X1 --> I2[Remote self-install]
    I2 & X2 --> I3[Prune old versions]
    I1 --> I4[xtask dist]
    C3 & U1 & I2 & I4 & X2 --> V1[Manual verification]
    V1 --> D1[Docs + dsh migration]
```

The first usable milestone is **Client session**: attach, detach and exit
over ssh to a host where `acs` was installed by hand. **Reconnect + resume**
and **Remote self-install** make it a `dsh` replacement.

## 12. Decisions

| # | Question | Decision |
| --- | --- | --- |
| 1 | Name | `acs`, after the repository |
| 2 | Remote binary provisioning | Every complete binary, macOS or Linux, carries slim Linux payloads and can install a complete copy on any Linux remote; ELF self-copies (§8.1) |
| 3 | Reconnect on by default | Yes. Resume after a drop is automatic because the running client knows the session; re-attaching from a new client uses the session name, which always exists — `main` for the first session by default, numbered with `--new`, and picked from a menu by plain `acs <host>` (§4.4, decision 7) |
| 4 | Takeover vs. mirrored clients | Takeover (§4.2) |
| 5 | Escape key | Ctrl-] Ctrl-] with a 400 ms window, configurable (§6.2) |
| 6 | Multiple users per host | Per-uid socket directory with ownership and peer-uid checks; per-version installs; on shared accounts, client identity with confirmed cross-identity takeover (§4.5) |
| 7 | What plain `acs <host>` attaches | Revisited at the user's request (2026-09-18). It used to mean `main` always, created if absent, so that the default "never depends on what else happens to exist". In use that meant a detached session under another name (`--new`'s `2`, a named one) was only found by `acs list` and retyping its name, and `acs <host>` with `main` attached elsewhere took it over (or asked to) instead of giving a fresh shell. Now it lists the sessions first: with none detached it creates one (`main` if free, else numbered), otherwise it shows a menu of the detached ones (§4.4). The list costs no second connection since decision 8. The predictable form stays: `acs <host> <name>`, and without a terminal plain `acs <host>` is still `main` |
| 8 | One connection for the session menu and the attach | Revisited at the user's request (2026-09-19). The menu first listed with a `_proxy --list` side call and the attach dialed its own connection, since "reusing one connection for both is not worth a second proxy mode". In use the second full ssh handshake (TCP, key exchange, auth) cost a few hundred ms before every plain `acs <host>`, more through a jump host, and a hardware key needed two touches. The session call cannot share a multiplexed connection (it opts out on purpose, §3), so the fix is the proxy mode after all: `_proxy --pick` lists, ends sessions and then relays the session the client's HELLO names, on one connection (§4.3, §4.4) |
| 9 | Listing: an option or a command | Revisited at the user's request (2026-09-19). Listing was `dsh`'s `-l`/`--list` option, and without a host it listed every alias — an option doing a whole-program action, as a command would. Now it is the command `acs list [<host>]`, beside `acs config` and `acs upgrade`: one host with a host, every alias without. The per-host form moved too rather than staying `acs <host> --list`, so that listing has one spelling. `list` is reserved as a first argument (a host of that name: `user@list`, an option first, or `acs list list`), and `-l`/`--list` are removed outright, with a usage error pointing to `acs list` — acs has no compatibility contract to keep yet (§7, §7.4) |
| 10 | Reusing an ssh master (acs-9n3) | Revisited 2026-09-23, with the per-phase timings of acs-pgn in hand. §3 set `ControlMaster=no` outright because a reconnect can hang on a dead multiplexer — but that hazard is the redial's, and the price was a full handshake (and a second hardware-key touch) on every first connection, `acs list <host>` and reattach. acs now keeps **its own** master — its own `ControlPath` under `/tmp/acs-mux-<uid>`, its own `ControlPersist`, never the user's — for the first connection and side calls, and `acs list` over every alias joins one that is up but never starts one (acs-hmv: 33 ms against 50 ms per listing on loopback); a redial still opts out, and ends the master the lost link ran on when what ended that link says the connection failed rather than only the channel on it (acs-n1m, §7.1 — a protocol error is bytes arriving, so the connection is up and every sibling session on the master keeps it; so is an ssh that exits with the remote command's status rather than its own 255, acs-b4f); a dial that joins a master must produce its marker within 2 s or the master is ended and the dial made again on its own connection; a session with a `-L` has no master, because a forward asked of a client is opened by the master and would outlive the session. Measured over ssh to a container on loopback, where a handshake costs almost no round trips: 51 ms to `ACS-READY` cold against 13 ms on the master. Every reason acs cannot vouch for the socket's directory costs the speed-up and nothing else; `ACS_CONTROL_PERSIST=0` restores the old dial exactly (§3, §7.1) |
| 11 | The suite-wide test deadline `T` (acs-hsw) | Decided 2026-10-28 on acs-2dc's measurements: `T` stays 30 s. Moving it from 30 s to 300 s took `tests/client.rs` from 86 failures in 850 to 6 under deliberate I/O starvation, but the same load without the I/O pressure was already 850 of 850 green, so what a longer `T` buys is a pass under starvation, at the price of every genuine hang reporting minutes later — and it is not one change but many, since the suite's minute and two-minute timers are sized to outlast `T` and would have to move with it (since acs-3sk9 they are derived from `T`, so that part is one edit). Instead the limit is written down: the suite is not expected to pass under sustained I/O starvation, a dial-wait red beside heavy I/O is re-run alone before it is read, and a red on an idle machine is a bug (§9.1) |
| 12 | The dead-link timeout: fixed, shorter or RTT-adaptive (acs-vq1) | Decided 2026-10-28 with acs-pgn's per-phase timings in hand: it stays a fixed 10 s, with a `PING` after 3 s of silence and `ACS_DEAD_MS` as the override. Silence that netwatch does not explain is mostly a blip the existing TCP connection rides out, and a redial cannot succeed before the path is back anyway, so a shorter interval mainly turns survivable blips into redials — each one discarding typed keys, repainting the screen and costing a full handshake (51 ms cold on loopback, several round trips and possibly a key touch on a real host). An RTT-adaptive interval is decided by its floor on every real path, since a few round trips are under a second and the floor must exceed the ping interval; and the silence it must survive (a stalled host, output queued on a slow or bufferbloated uplink) is what an idle round trip underestimates. The fast cases are covered already: netwatch in 2 s, a closed connection at once. Reopen on `-v` evidence of drops netwatch missed whose redial then succeeded at once (§5.3) |
| 13 | The copy's size budget (acs-hofu.11) | Decided by the maintainer 2026-10-28: the copy role (`acscp`, `acs cp`, `acs _cp`; ACSCP_DESIGN decision 13, goal 7) may cost **100 KB of the x86_64 musl slim build**, replacing 50 KB. Phases 1 and 2 measured 56,840 B against the old 50,000 B, with no single cheap trim left to close the gap; the larger figure lets the copy ship in release builds (acs-hofu.3) and leaves about 43 KB for phase 3's resume and redial. The overall budget (slim ≤ 1.15 MB, complete ≤ 2.3 MB, goal 2) is unchanged and still holds with the copy in (§8.1) |
| 14 | Two copies writing one part (acs-hofu.13) | Decided 2026-10-28: **one writer per `.<name>.acscp-part`, by an exclusive `flock`**. A lost link's `acs _cp` lives on until its own liveness ends it (`ACS_DEAD_MS`), still writing what reached it, while the redial's `acs _cp` opens the same part to resume it; two writers would leave bytes past the hashed prefix that nothing re-checks. A receiver takes the part's lock before it measures it and holds it until the file is renamed or given up; a redial's receiver that finds it held answers nothing for that file — the sender's window carries the rest on — and tries again every 100 ms, then measures and hashes what the old one left. Locked, the part must still be the file at its name, or it was renamed into place or removed by its last holder and is opened again. Past twice `ACS_DEAD_MS` the file fails `in use by another copy` and the part is left to its holder; a filesystem without `flock` is written as before. Chosen over having the old end close the part on a lost link: nothing makes the old end learn of the loss before the client redials — the client redials at once on its own detection, which may come first — so only the new end can be made to wait, and the lock also keeps two concurrent `acscp` runs of one file apart |
| 15 | A copy between two hosts (acs-hofu.6) | Decided 2026-10-28, carrying out ACSCP_DESIGN §5.6 and its decision 10: `acscp h1:a h2:b` dials an `acs _cp` receiver on `h2`, then a sender on `h1`, and `cp::relay` splices their frames, as `scp -3` routes a copy through the local machine. Nothing in the middle opens a file. **Each frame is decoded on its way through**, which is the receiver's own check that a name is one path component, so a `..` or `/` from the source host ends the copy before the target host sees it; the top-level names asked for are the target's receiver's to enforce, as it holds the list (ACSCP_DESIGN §5.4). Each end may send only its own direction's messages after its `WELCOME` — a receiver that sends a `FILE` is a protocol error — and `PING`/`PONG` are each link's own, with each link's own liveness; a side held back because the other's queue is full is not blamed for its silence. A lost link ends the copy, saying it does not reconnect: §7's redial wants an endpoint to resume from, and the relay is neither. The part stays on the target host, and the same command run again resumes it, since the receiver's `HAVE` and the sender's `RESTART` pass through like any frame. A sender's end of output after its `END` is no loss — only the receiver's `DONE` is still owed. Sources on several hosts are one relay per source host, in the order the command line names them; a source may be on the target's own host. Several sources in all need the target to be a directory, which the target's `WELCOME` says (each relay's receiver is told only its own host's names). The install's once-per-process guard is per destination (ACSCP_DESIGN §10.3 item 7), so two fresh hosts are each installed on their own connection. Local and remote sources together, and downloads from several hosts, were refused here and are decision 17's |
| 16 | Remote wildcards (acs-hofu.7) | Decided 2026-10-28, carrying out ACSCP_DESIGN §5.4 and its decision 4: `acscp 'host:logs/*.gz' .` is expanded by **`acs _cp` itself**, since nothing goes through a shell after the prelude. A path component is a pattern when it holds `*`, `?` or `[`; `*` is any run, `?` one character, `[abc]`/`[a-z]`/`[!…]`/`[^…]` one in or out of a set, `\` takes the next character literally, and a `[` with no `]` is itself. A name beginning with `.` is matched only by a pattern that begins with one, as a shell's glob does. Every component may be a pattern; the far end walks them one directory at a time, in byte order, and a pattern that matches nothing is a `SKIP` saying `no match`. A component with no wildcard is a plain name, compared as it is. **The receiver admits at the top level any name the last component matches** — the check modern `scp` makes — so a far end answering `logs/*.gz` with `.bashrc` is refused as before; nesting is still only by `DIR`. An upload's names are sent to the receiver escaped (`glob::literal`), so a file called `[x]` matches only itself. A wildcard source needs the target to be a directory, as several sources do — checked before the dial for a download, from the target's `WELCOME` for a copy between two hosts, where the source host expands it and the target host's receiver admits by it. A remote path meant literally that holds a wildcard character is written with `\` before it, as for `scp` |
| 17 | Local and remote sources in one copy, and downloads from several hosts (acs-hofu.14) | Decided 2026-10-28, beyond ACSCP_DESIGN §5.6 and §12, which do not cover the case: `acscp a h1:b dst`, `acscp a h1:b h2:dst` and `acscp h1:a h2:b dir` are **run in parts, with the pieces that already exist** — no new protocol, endpoint or relay mode. The remote sources are grouped by host, in the order the command line first names each; **each host's group goes first, in turn** — a download per host into a local target, a relay per host (decision 15) into a remote one — **then the local sources**: a local copy into a local target, one upload into a remote one. Each part is its own connection (or connections), with its own redial where it has one. **Several sources in all, or a wildcard among them (decision 16), need the target to be a directory, decided once over the whole command line:** a local target is looked at before anything is dialled; a remote one is checked by the first part, a relay, from the target's `WELCOME` before any data goes — which is why the hosts go first: a lone local file uploaded first would be written as the target before the relay could find it is not a directory. The local sources are checked before anything is dialled, as for any copy (ACSCP_DESIGN §4.2); one that fails is reported and skipped, and the rest of the copy goes on. Every part's counts are summed into one report and exit status; **a part that breaks off ends the copy** and the parts after it are not run, so the same command run again finishes it from the parts already written. Chosen over one interleaved stream (a sender that walks local files and relays remote ones on one target link), which would mean a new endpoint for a case taken "when someone misses it" in the copy's last 10 KB of budget (decision 13); the parts cost nothing new — the x86_64 slim build shrank, since the grouping by host became one function the download and the relay share (§8.1) |
| 18 | `ConnectTimeout` through a proxy (acs-7sti) | Decided 2026-11-05, after a jump host's password typed in more than 10 s gave `Connection timed out during banner exchange` and a fresh dial, every time. OpenSSH applies `ConnectTimeout` to the TCP connect **and** the banner exchange; through a `ProxyJump` or `ProxyCommand` the outer ssh's connect is to the proxy's pipe, so the option bounds nothing but the banner, which waits on the jump host's login. **A session dial through a proxy goes without it**, and acs's own deadlines bound it — 30 s on a redial (`ACS_REDIAL_TIMEOUT_MS`), 120 s on the first connection (`ACS_DIAL_TIMEOUT_MS`) — as they already bound a password asked by the host itself. A redial's 30 s bounds a silent host, not a person: once ssh takes the terminal for a prompt, the redial has the first connection's 120 s from that hand-off (acs-u904, revisited 2026-11-26 — a jump host's password typed in more than 30 s was otherwise cut off on every redial, the very failure this decision was made for), and still a deadline, so a hung prompt ends in a fresh dial rather than holding the client; a dead network is still seen by netwatch (§5.3), and a `ConnectTimeout` the user's own config sets for the jump host still applies to it. Whether a dial is proxied is `ssh -G` with the command line's options, asked before **every** session dial (a few ms) rather than once, because an alias may move the destination between dials; it covers `-J`, `-o ProxyJump`/`ProxyCommand` and ssh_config alike, and where it fails or takes more than 2 s the option stays. Direct dials keep `ConnectTimeout=10`, so a redial into a dead network still fails fast. Chosen over dropping the option everywhere, which would cost that fast failure, and over a longer fixed value, which only moves the cut-off. `acs list` keeps it: it runs in `BatchMode`, where nobody is typing (§3, §7.3) |
| 19 | Running a command as ssh does (§7.7) | Decided 2026-11-17. `acs host -- cmd` used to fall into the session menu, which could attach a detached session and silently drop the command, and a command was exec'd as an argv, so `acs host s -- 'a \| b'` looked for a program called `a \| b`. Now **a command with no session named is a one-shot**, in a new numbered session that ends with it, and **every command is read by the login shell, its words joined with spaces**, as ssh and `dsh` (which ran through `ssh -t`) both did — one rule for quoting, the one ssh users already know. **Without a terminal, acs execs ssh** rather than carrying a pipe through a session: a pty cannot carry binary data, separate stderr or an end of file, and a resumable pipe needs per-stream offsets and an EOF frame in the protocol (§5.1) — a follow-up, not this change. The price is no resume for a piped command, the same as ssh's. **Superseded by decision 21** (acs-182f): a command without a terminal now runs on pipes in a session of its own, and resumes |
| 20 | Port knocking's size budget (acs-fode) | Decided by the maintainer 2026-11-18: **trim, then raise**. Port knocking (KNOCK_DESIGN goal 6, §11.3) was expected to cost under 10 KB of the x86_64 musl slim build and measured 34,344 B against 0.21.0, taking slim to 1,177,552 B and complete to 2,360,963 B — past the 1.15 MB / 2.3 MB budget, so `cargo xtask dist` (and with it a release) failed. Trimmed first, without dropping anything the design promises: the stderr watch behind the hint (1,592 B), one key setter for `--knock` and the file's mapping (1,632 B), the UDP knock through the TCP knock's socket calls (616 B), no `Node` clone in `acs config` (688 B) and fewer `format!`s (400 B) — 4,928 B in all, leaving the knock at 29,416 B (§8.1 has every target and each cut). Then the overall budget was **raised to slim ≤ 1.18 MB and complete ≤ 2.36 MB** (goal 2), just above what remains — x86_64 Linux 1,172,624 B slim and 2,351,876 B complete; aarch64 Linux 1,039,960 B and 2,219,212 B; aarch64 macOS 874,080 B and 2,051,056 B; x86_64 macOS 968,568 B and 2,157,024 B — with 7,376 B and 8,124 B of x86_64 Linux room. The copy's own 100 KB (decision 13) is unchanged |
| 21 | A command without a terminal, resumable (acs-182f, §5.5) | Decided 2026-11-19, carrying out decision 19's follow-up. `acs host -- cmd` without a terminal **runs on pipes in a session of its own** instead of exec'ing `ssh -T`: byte-exact, stderr apart, end of file passed and the exit status kept, as before, and now a dropped link resumes — a long `tar c \| acs host -- tar x` over a flaky link was the case. **Both streams share the one ring as records** (a tag, a `u16` length, the bytes) under its one offset, rather than a DATA per stream with a ring and an offset each, so HELLO, WELCOME, DATA and resume are unchanged and the client demultiplexes; **the client ACKs the output it has written out** and the master never overwrites past that ACK, attached or not, since a pipe has no screen to repaint a gap; **an empty INPUT is the end of input** at its sequence, resent after every WELCOME and applied once; **EXIT goes once all output is sent, and the master waits for the client's DETACH** before it ends, so an EXIT lost with a link is sent again on the resume. One trailing HELLO byte (`pipe`), no new frame type, `PROTO_VERSION` unchanged: only a master of the client's own version ever sees it. What it costs: acs on the host (installed as for any session), and a command whose client never returns stays until ended from the menu, like a detached session (bounded since, by decision 22). It fit the size budget (decision 20) with a trim: about 4.1 KB of x86_64 slim for the feature, and 6.4 KB saved by dropping the derived `Debug` of `Msg` from the two runtime messages that printed a whole frame — what acs-1cco's `Msg::kind` is for (§8.1) |
| 22 | How long a piped command waits for a client that never returns (acs-f1sp, §5.5) | Decided 2026-11-19, bounding what decision 21 left open: a master on pipes waits for its client's DETACH so that an EXIT lost with a link is sent again, and a client killed with `SIGKILL`, or on a machine that is gone, left it — and its ring — until someone ended it from the menu. **Once the command has ended and nobody is attached, the master waits a week** (`ACS_PIPE_UNCLAIMED_MS`) and then ends as at a DETACH. The bound is set by how long a real client can be away and still come back, not by how long a link takes to fail: a client that has a session never stops redialling (the backoff tops out at 30 s, and `persist` pings every `reachability_interval`), so any client still running returns within seconds of its network — unless it was not running, which is a laptop asleep overnight or over a weekend, or a client stopped with Ctrl-Z. A day would strand the weekend; a week outlasts it with room, and costs one idle process and one ring (1 MiB by default) per abandoned command. **The clock runs only while nobody is attached and the command has ended** (its status, end of file on both streams): an attached client holds it back, EXIT in hand or not, and a command still writing — blocked on a ring full of unacknowledged output — is a running session and, like a detached one, never given up on. Every attach restarts it. Chosen over starting it only once all output has been sent, which would leave the case it is for — a client killed with output still in the ring — unbounded. **A client back after the bound is told so**: its resume finds no session, from the proxy or from a later session under the freed number, which a piped resume of another instance never attaches or takes over; acs says the command's session has ended and its exit status and unwritten output are lost, and exits 4. It costs 248 B of x86_64 slim and 664 B of complete (§8.1) |
| 23 | The fixes of 0.24.0 over the size budget | Decided by the maintainer 2026-11-26: **trim, then raise**, as decision 20 did. The 36 fixes between 0.23.0 and 0.24.0 took x86_64 Linux to 1,192,856 B slim and 2,392,626 B complete — past the 1.18 MB / 2.36 MB budget, so `cargo xtask dist` failed and 0.24.0 was tagged but never published. Trimmed first, without dropping anything a design doc promises or any behaviour a fix added: no `sort_unstable` of the descriptors `close_range_except` keeps, a scan instead (4,184 B), and one owner helper for the socket directory's refusals with a `Vec` stack for its symlink walk (672 B) — 4,856 B in all (§8.1 has every target and each cut). Then the overall budget was **raised to slim ≤ 1.2 MB and complete ≤ 2.4 MB** (goal 2), just above what remains — x86_64 Linux 1,188,000 B slim and 2,382,097 B complete; aarch64 Linux 1,052,096 B and 2,246,193 B; aarch64 macOS 874,320 B and 2,067,728 B; x86_64 macOS 976,960 B and 2,190,256 B — with 12,000 B and 17,903 B of x86_64 Linux room. The copy's own 100 KB (decision 13) is unchanged |
| 24 | tunnel_via and its fix over the size budget (acs-ios4) | Decided by the maintainer 2026-12-12: **raise**, without a trim. 0.25.0 (`config.local.yaml`, acs-o3v6; `tunnel_via`, acs-s9hl) left x86_64 Linux at 2,399,888 B complete, 112 B under the 2.4 MB budget; the fix that skips a jump host which is this machine (acs-ios4) took it to 1,197,632 B slim and 2,401,320 B complete, 1,320 B over. The overall budget was **raised to slim ≤ 1.21 MB and complete ≤ 2.42 MB** (goal 2), leaving about 12 KB slim and 19 KB complete of x86_64 Linux room. The copy's own 100 KB (decision 13) is unchanged |
