# acs — verification

**Status:** Automated end-to-end checks pass (2026-09-24; the installer
suite, `scripts/test_install.sh`, back from stale on 2026-10-27, acs-t8t;
acscp's over real ssh and across accounts on 2026-10-28, acs-hofu.8;
acscp's by-hand checks, a closed lid and an `scp -r` timing, on 2026-11-05,
acs-hofu.15; port knocking against a real knockd on 2026-11-18,
acs-8l1v.6);
the checks that need a person at a real terminal are listed at the end, not
yet done.

What the unit and integration tests cannot show is checked here: acs over a
real ssh connection, against a real host, with real terminal programs and
real interruptions. `scripts/e2e_ssh.sh` automates everything that can be
automated; `scripts/test_linux.sh` covers Linux, multi-user isolation, the
network watcher against the real kernel, and port knocking against a real
knockd. `scripts/test_linux.sh --only netns` (or `multiuser`, `knockd`, or
any file under `tests/`) runs one of those with the
same container and flags, which is the way to iterate on it (acs-pjk).

The tests behind those two scripts — `tests/e2e_ssh.rs`,
`tests/multiuser.rs`, `tests/netns.rs` and `tests/knockd.rs` — are
`#[ignore]`, and the scripts
ask for them with `--include-ignored`. A plain `cargo test`, and so
`scripts/verify.sh` on a Mac, counts them as ignored in each binary's
summary instead of passing them unrun, and `scripts/verify.sh` ends its test
step with the total it left out (acs-hdj4). One asked for outside its
script fails rather than returning early, so a green run of a script means
those tests ran.

## Environment

- Client: `dist/aarch64-apple-darwin/acs` (complete build from
  `cargo xtask dist`), macOS on Apple silicon.
- Host: Alpine Linux container (`scripts/e2e/Dockerfile`) running OpenSSH
  `sshd`, users `dev`, `solo` (the user the system-wide install is
  checked as, with no acs of its own) and `copier` (first reached by
  `acscp`, so the copy's own first-contact install is checked) accepting
  only a freshly generated ed25519 key, reached
  as `acs -F /dev/null -i <key> -p <port> … dev@127.0.0.1` (a free port docker
  picks, or `ACS_E2E_PORT`). The image sets `AllowTcpForwarding yes`, which
  Alpine ships as `no`, so that `-L` can be exercised at all; that is a test
  fixture and not something acs installs or asks a host for.
- Linux suite: `rust:alpine` container, musl, run as root with users `alice`
  and `bob`.

## Results

| Check | How | Result |
| --- | --- | --- |
| First contact installs acs | fresh host; client streams its Linux aarch64 payload, `_install --finish` completes it — on the session's own connection since acs-6k2 (2026-10-27) | Pass — installed, session attached; `e2e_01` 0.21 s against 0.47 s before, and one ssh invocation where there were four |
| `-i` selects the key | same command without `-i` (`IdentitiesOnly=yes`, `BatchMode=yes`) | Pass — exit 255 without it, works with it |
| `-L` forwards a port, and only on the session's ssh | `scripts/e2e_ssh.sh` (`e2e_14`): `acs -L <free port>:127.0.0.1:22 … dev@127.0.0.1 fwd`, the port read with a plain TCP connect, `acs list` given the same `-L` while the session holds the port, then the session's ssh killed to force a redial (2026-09-23) | Pass — the container's sshd banner comes back through the port; the `acs list` side call succeeds and its stderr never names the port, so its ssh never asked to bind it; after the redial a new ssh rebinds the port and the banner comes back |
| The ssh master acs owns | `scripts/e2e_ssh.sh` (`e2e_15`, acs-9n3): a session, detached, then the same `acs` again; `ssh -O check` on acs's control socket between each step; then the host's `sshd-session` killed to force a redial (2026-09-23) | Pass — the detach leaves one master (`0600` socket in a `0700` directory), the reattach is served by that same pid rather than a second one, and the redial after the kill ends it (`-O check` then fails). Measured: 51 ms to `ACS-READY` cold against 13 ms on the master, over loopback where a handshake costs almost no round trips |
| The system-wide install alone, over ssh | `scripts/e2e_ssh.sh` (`e2e_16`, acs-1gy): root puts this tree's Linux build at `/usr/local/lib/acs/<version>/acs` (root-owned, `0755` throughout), then `acs solo@127.0.0.1 sys` as a user with no acs under `$HOME`; the container's process list read while attached, and solo's `~/.local/share/acs` and `~/.local/bin` after (2026-10-27) | Pass — attaches with no "installing acs", the proxy runs as `/usr/local/lib/acs/<version>/acs _proxy …`, and solo is left with no copy and no link of its own. Shown red first by making root's binary `0775`, which the prelude refuses: solo then got a first-contact install, and its proxy ran from `/home/solo/.local/share/acs/<version>/acs` |
| acscp's own first contact | `scripts/e2e_ssh.sh` (`e2e_18`, acs-hofu.8): `acs cp -v hello.txt copier@127.0.0.1:` to an account nothing has reached, with no system-wide install on the host; then `~/.local/bin/acscp` and `~/.local/bin/acs cp` run on the host as copier; then copier's version directory set to 2000 and a download made (2026-10-28) | Pass — "installing acs … installed acs 0.17.0" on the copy's own connection and the file landed; `acscp -> acs` beside the `acs` link, and both names copy on the host; `acs _cp` brought its version directory's mtime to now. Shown red first by accident: run after `e2e_16` left root's copy in `/usr/local/lib/acs`, the first contact attached on that and installed nothing, so `e2e_16` now removes it |
| acscp `-r -p` round trip | `e2e_19`: a tree of five files (modes 0640/0755/0600/0644/0604, mtimes 2001–2011, an empty file, a 3 MB one, a name with spaces and brackets) up with `acs cp -r -p tree dev@127.0.0.1:`, read back with `stat` on the host, then down with `acs cp -r -p dev@127.0.0.1:tree back` (2026-10-28) | Pass — every mode and mtime as sent on the host; `diff -r` clean; modes and mtimes equal after the round trip |
| acscp resumes after a killed link | `e2e_20`: a 200 MB file (`ACS_E2E_CP_MB`) uploaded with `-v`; a watcher inside the container kills dev's `sshd-session` once the host's `.big.acscp-part` holds a quarter of it (2026-10-28) | Pass — two runs: killed at 53,018,624 and 54,099,968 bytes, the copy redialled by itself and resumed after 53,051,392 and 54,263,808 bytes (the part, not a resend), sha256 equal, no part left; about 1.4 s for the whole copy over loopback |
| acscp rides the session's master | `e2e_21`: a session up on acs's master (`ACS_CONTROL_PERSIST=300`), then an upload with `-v` and a download; sshd's own "Accepted publickey" lines counted before and after, `ssh -O check` on the socket (2026-10-28) | Pass — both copies on the session's `ControlPath`, no new login (41 before, 41 after), the same master pid and still one socket, and the session's ticker consecutive throughout |
| acscp across Unix accounts | `tests/multiuser.rs` under `scripts/test_linux.sh` (acs-hofu.8): alice, with her own per-version install, copies into bob's `0755` directory by upload and by a local copy, and downloads bob's `0600` file; then alice's and bob's version directories and a stale version of alice's set a year back before a copy of alice's (2026-10-28) | Pass — every copy into bob's directory fails "Permission denied" and leaves nothing there, not even a part; the download fails and nothing reaches alice. `acs _cp` touched alice's version directory only — bob's is untouched — and pruned nothing |
| acscp through a closed lid, by hand | acscp 0.19.1 on macOS arm64 over Wi-Fi to tolot (Ubuntu, OpenSSH 8.9p1): `acscp -v big tolot:acscp-big`, `big` 2 GiB of random bytes, the lid closed for about a minute at 57%, no external display (2026-11-05, acs-hofu.15) | Pass — on wake "no answer from the far end — reconnecting now", the redial ready in 1.3 s, then "resuming after 1233846272 bytes already there" (the meter stood at 57%, 1.1 GB); "1 written, 0 failed, 2.0GB in 608.7s", sha256 equal on both ends, exactly 2147483648 bytes, no part left. The dead-link timer found the lost link: the network watcher's `PF_ROUTE` hints across the sleep all read "still on" the same addresses, rightly not a change, since the Mac woke on the same network |
| acscp `-r` against `scp -r`, by hand | the same Mac, Wi-Fi and host (local OpenSSH 10.5p1): a tree of 2,000 files of 4 KiB and three of 100 MiB (2,003 files, 308 MB), copied with `scp -q -r` and `acscp -q -r` alternately, three runs each, the target removed before every run (2026-11-05, acs-hofu.15) | Pass — `scp -r` 578.1, 502.7 and 502.1 s; `acscp -r` 81.7, 69.4 and 72.3 s. Medians 502.7 s against 72.3 s, about 7× faster, every run complete and exit 0. That the gap is `scp`'s per-file round trips (SFTP by default since OpenSSH 9.0) against acscp's headers sent ahead of their data is the likely reading, not one measured |
| A redial through a ProxyJump host that prompts, by hand | acs 0.19.1 on macOS arm64 to tolot through nathan (Ubuntu) as `ProxyJump`, from a test-only `-F` config: once with nathan asking for a password (`PubkeyAuthentication no`), once with a passphrase-protected key and no agent (`IdentityAgent none`); a session up with `-v`, then every `ssh` of it killed with `pkill -f 'ssh .*930-'` (2026-11-05, acs-930p) | Pass, both — on each redial the jump host's prompt came up at once (ssh spawned and prompting within 7 ms), and once it was answered the same session resumed with the shell as left. The hand-over of acs-8ax reaches the jump ssh: it stops in the same process group and is given the terminal. Three faults seen along the way, filed: `ConnectTimeout=10` cuts the prompt off after 10 s, since through a proxy it covers the banner the jump's login holds back (acs-7sti, since fixed: a proxied dial goes without it, DESIGN §12 decision 18); the remote's terminal modes stay on through the prompt, so a pasted passphrase carried bracketed-paste markers and was refused (acs-9t7p); and `-v` lines print into the prompt (acs-esyy) |
| vim | `vim -u NONE -N`, then `:q` | Pass — alternate screen entered and left, exit status 0, terminal restored |
| OSC 52 and OSC 8 | program prints a clipboard write and a hyperlink | Pass — both byte-exact at the client |
| Kitty keyboard protocol | program pushes kitty flags; client sends Ctrl-] Ctrl-] d as `CSI 93;5u` | Pass — detaches; the pushed flags are popped on the way out |
| Mouse reports | program enables mode 1000; client sends an X10 report | Pass — program receives `1b 5b 4d 20 21 21` |
| Killed connection | the host's `sshd-session` for the connection is killed mid-stream | Pass — reconnect, numbered output consecutive, nothing lost or repeated |
| A piped command after a killed connection | `scripts/e2e_ssh.sh` (`e2e_23`, 2026-11-19, acs-182f): `acs dev@127.0.0.1 -- 'echo first; …; seq 1 200000; echo last-err >&2; exit 3'` into a pipe, the host's `sshd-session` killed after `first` and before the `seq` | Pass — redialled and resumed on pipes (DESIGN §5.5): stdout byte for byte, `last-err` once on stderr, exit status 3 |
| An alias's `tunnel_via` through a jump host | `scripts/e2e_ssh.sh` (`e2e_24`, 2026-12-12, acs-s9hl): alias `inner` (the container's own sshd on port 22, `-F` ssh_config) with `tunnel_via: gate`, `gate` the container on its published port; `acs -F … -v inner` | Pass — `-v` named the jump host and `ssh -J jumpbox`, the session came up, and sshd logged a login from 127.0.0.1, which only the jump can make (a direct login comes from Docker's gateway, 172.17.0.1) |
| Frozen host | `docker pause` for 4 s beyond the dead-link timeout | Pass — dead link detected in 3.0 s (`ACS_DEAD_MS=3000`), resumed with no loss |
| `acs list <host>` | over ssh after the sessions above | Pass — sessions listed |
| `acs list` on every alias | no host; aliases `box` (the container) and `gone` (192.0.2.1, answers no ping); ssh in `BatchMode` | Pass — `box` sessions under a HOST column, one stderr line for `gone`, exit 255 |
| `user@<alias>` | `acs dev@box` where alias `box`'s only entry says `user: nobody` | Pass — logs in as `dev` (2026-09-18) |
| Ctrl-L after reconnecting | a program reporting each byte it receives: a new session, then a re-attach, then the `sshd-session` killed | Pass — nothing to the new session, one `0c` after the re-attach and one after the resume (2026-09-18) |
| `identity_file` | no `-i`; the key only at `~/.ssh/id_box` under a HOME of the test's own, named by a host entry over a missing alias key, then by an alias | Pass — both log in; acs expands the `~` (2026-09-18) |
| Session menu | plain `acs dev@127.0.0.1` with sessions `menu-a` and `menu-b` detached: cursor to `menu-b`, `x`, `y`, then `menu-a`'s number | Pass — `menu-b` ended and gone from the menu, `menu-a` attached (2026-09-18); with `-v`, one `running ssh … _proxy --pick` from the list to the attach (2026-09-19) |
| The prelude's check of the binary it execs | `ssh::tests` on macOS (BSD `ls`) and in `rust:alpine` (busybox `ls`), plus the shell walked by hand against GNU coreutils 9.1 in Debian (2026-09-24, acs-gov): a real binary and a symlinked one, each with a safe and an unsafe target, and a relative link, a chain of links, a link into a world-writable directory, a link *in* one, and a dangling link | Pass on both platforms — the mode and owner examined are the target's, and every directory the link passes through is checked. Shown red first by putting the old check back: it refused the safe symlink on Linux (with a message about permissions that were not the problem) and ran the world-writable one on macOS without a word. `ls -ldnL` follows the link identically on busybox 1.36.1, coreutils 9.1 and BSD `ls`; the three differ only on a dangling link, which `[ -x ]` rejects before the mode is ever read |
| The system-wide install path, really populated by root | `tests/multiuser.rs` under `scripts/test_linux.sh` (2026-09-24, acs-6w9): root writes `/usr/local/lib/acs/<version>/acs` and alice and bob run the prelude against it; then the directory made `0777` and `0775`, the binary made `0775`, the file chowned to bob, and the directory chowned to bob; and the same owners tried at the `$HOME` candidate | Pass — both users exec root's binary, and every loosening is refused by name: the writable cases say "is writable by others" with the mode, the third-uid cases say "is owned by uid N, not by you or root", and each prints `ACS-NEED` so the client installs instead. Shown red first by putting acs-08m's `= $acs_u` back alone: root's binary was refused to alice at both paths, which is the defect |
| The network watcher's platform half, Linux netlink | `tests/netns.rs` under `scripts/test_linux.sh` (2026-09-24, acs-4i2): a dummy interface created, brought up, addressed with `192.0.2.7/24` and torn down again in the container's own network namespace (`--cap-add NET_ADMIN`), against a real `NETLINK_ROUTE` watcher | Pass — the descriptor becomes readable after each `ip` command, and the test never writes to it, so the message is the kernel's own multicast; a bare interface is a message and not a change, an addressed one is both, and the address going away is a change again. Since acs-0n8 it also puts the address back and drops the answer without acting on it, and the interface going away again is then *not* a change — the networks held move where a caller acts and nowhere else. Shown red both ways first: subscribed to no netlink group, the kernel "said nothing about an interface appearing"; with acs-6p8's comparison removed, "an interface with no address is not a change" failed |
| Port knocking against a real knockd | `tests/knockd.rs` under `scripts/test_linux.sh --only knockd` (2026-11-18, acs-8l1v.6): in `rust:alpine` with `--cap-add NET_ADMIN`, Alpine's `knock` 0.8.2 (`Interface = lo`), `iptables` 1.8.13 (nf_tables) and OpenSSH's sshd on the container's loopback. Port 22 dropped on `lo` except `ESTABLISHED,RELATED`; knockd opens it on `7000,8000:udp,9000` with `iptables -I INPUT -s %IP% …` and `cmd_timeout = 3`. Loopback rather than a second namespace, which needs `CAP_SYS_ADMIN`; it is the same `INPUT` chain, conntrack and libpcap. Three checks over real ssh, as user `knocker` with acs pre-installed: (1) plain ssh times out, then `acs --knock 7000,8000:udp,9000 -v knocker@127.0.0.1` comes up; (2) `--knock 7001,8001:udp,9001`; (3) an alias from the configuration file with the mapping form (`delay: 100ms`, `wait: 300ms`), a session kept past knockd's `stop_command` and 2 s more | Pass, 3 of 3 in 22 s. (1) knockd logs `OPEN SESAME` for 127.0.0.1 from acs's TCP SYN and UDP knocks, `-v` says `knocking 127.0.0.1 (127.0.0.1): 3 knocks, 50 ms apart, then 200 ms` and a `knocked` phase, no port printed. (2) knockd opens nothing, ssh's connect times out, acs exits 255 with the hint. (3) After `command timeout` the rule is gone and plain ssh is refused, yet the session echoes a line typed then, with one knock and no redial. Shown red first by leaving the `ESTABLISHED,RELATED` rule out: the session lost its connection at `cmd_timeout`, acs knocked and redialled, and came back (KNOCK_DESIGN §9 says exactly that), so the test failed on the second knock |
| Full test suite on Linux | `scripts/test_linux.sh` (2026-09-24, acs-cu8) | Pass, 36 tests back from red — found and fixed two Linux-only bugs first (a master stall under backpressure; a replaced binary breaking master start), and later 36 failures that were the *harness* being platform dependent: `ssh-keygen` is not in `rust:alpine` (25), and the fake remote's acs was a symlink, whose mode is `lrwxrwxrwx` on Linux, so the prelude's safety check refused it and every one of those remotes looked uninstalled (11) |
| Multi-user isolation | squatted and symlinked socket directories, foreign peer uid, per-user `main`, and (acs-9n3) a control-socket directory alice created before bob | Pass — bob refuses alice's directory by name and dials with no control path at all; his own comes up `0700` and his, and alice cannot list it (`rust:alpine` as root, `cargo test --test multiuser`, 2026-09-23) |
| Static Linux binaries run | `dist/*-linux-musl/acs --version` in Alpine (aarch64 native, x86_64 emulated) | Pass |
| macOS binaries signed | `codesign -v` on both complete macOS builds | Pass |
| One-line installer's link, by `should_link`'s rule | `scripts/test_install.sh` (2026-10-27, acs-feee), same releases and the same five runs as below | Pass, all nine cases in all five runs — the seven below, with the pinned case now pinned v0.12.0 installed beside v0.17.0 and the link left on v0.17.0, a link of ours to v0.12.0 moved forward to v0.17.0, and a user's own regular file at the link's name left alone with the installer saying so |
| One-line installer | `scripts/test_install.sh` (2026-10-27, acs-t8t) against the real v0.12.0 (the first signed release) and v0.17.0 releases, with the installer from `main` after acs-x57 and #228: macOS arm64 (curl), then `alpine:3` aarch64 (busybox wget, ash) and `ubuntu:24.04` aarch64 (curl), each as root and as a user | Pass, all seven cases in all five runs — default layout, pinned v0.12.0 then upgraded in place to v0.17.0, `ACS_INSTALL_DIR`, a `SHA256SUMS` signed by another key refused, checksum mismatch refused, missing version, unsupported platform. The checksum case now really reaches the checksum check: its local mirror's `SHA256SUMS` is signed by a throwaway key, and that case runs a copy of the installer with the throwaway key substituted for `release_key`, as `cargo xtask package` substitutes a fork's; the same mirror against the unmodified installer is the foreign-signature case. Back from stale since signing (acs-o9v): the old default `ACS_TEST_OLD=0.1.0` predated `SHA256SUMS.sig`, the mirror had no signature, and neither container image had `ssh-keygen` (now `openssh-keygen` on Alpine, `openssh-client` on Ubuntu), so the containers had never been reached since |
| One-line installer, after acs-x57 | the substituted script by hand (2026-09-25): `shellcheck` and `sh -n`; `scripts/test_install.sh` as far as the stale cases allow (latest into the default layout, pinned v0.15.0 then upgraded in place, `ACS_INSTALL_DIR`); the repository script and the **packaged** one run for real in `alpine:3` (busybox wget, ash) and `ubuntu:24.04`, as root and as a user; a fork-packaged copy run locally | Pass — all three reachable cases green, every container install landed the 0.16.0 release and ran it, and the fork's copy asks `https://github.com/someone/acs-fork/...` and nothing upstream |
| `acs upgrade` from GitHub, macOS | this code built as 0.1.0 (plain file), `acs upgrade --check`, then `acs upgrade` (2026-09-18) | Pass — replaced by the real 0.2.0 release; `codesign -v`: valid on disk, satisfies its Designated Requirement; no quarantine attribute |
| `acs upgrade` from GitHub, Linux | the same as a static aarch64 build in Alpine, which has no curl | Pass — downloaded with the wget fallback and replaced by 0.2.0 |
| Homebrew, macOS | `brew install michel-onstein/acs/acs` (the v0.3.0 formula from the tap), `brew test acs`, `brew audit --strict --online`, `brew style`, on macOS arm64 (2026-09-18) | Pass — installed from the release archive into the Cellar, `codesign -v` valid, `acs --version` 0.3.0 with both Linux remotes; audit and style clean |
| Homebrew, Linux | the same in the `homebrew/brew` container, aarch64 and x86_64 (emulated) | Pass — the static build installs and its test passes; the appended payloads survive brew's install |

## Still to check by hand

These need a person at a real terminal or a real network, and are not
claimed as verified:

- **Rendering and local scrollback** in the terminal you use (Ghostty,
  iTerm2, kitty, …). The byte stream is proven identical to the program's
  output, so this should hold; it has not been looked at.
- **Claude Code** as the remote program (mouse selection, auto copy). Not
  installable in the throwaway host.
- **The command-mode bell** in a real terminal (heard, or flashed, as the
  terminal is set up). Tests show the BEL byte arrives, and never inside an
  OSC the program is sending.
- **The Ctrl-L repaint** after a re-attach and a resume, in zsh, bash, vim,
  less and htop at a real terminal. Tests show the byte arrives once per
  reconnect and in order; how each program repaints has not been looked at.
- **htop and less** interactively. Covered only indirectly (vim, raw mouse and
  key paths).
- **A real Wi-Fi switch and laptop sleep/wake, on macOS.** Narrowed by
  acs-4i2, and no longer the same item on both platforms:
  - **Linux netlink is no longer by hand.** `tests/netns.rs` (the row
    above) makes the kernel create, address and remove a real interface and
    checks that the watcher's socket hears it and that `local_networks()`
    moves with it.
  - **macOS `PF_ROUTE` stays by hand**, and there is no prospect of
    automating it: the test would need the machine running it to really
    join another network, which CI cannot do. What is unproven is that a
    real roam, wake or VPN on macOS emits a message
    `netwatch::route_messages_matter` accepts **and** moves an address
    `LocalNet::usable` accepts — not merely that the client reacts when one
    does (that is covered by the stand-ins, `ACS_NETWATCH_FIFO` for the
    kernel's hint and `ACS_NETWATCH_NETS` for the machine's networks).
    Since acs-ft1 the same evidence also shortens the dead-link timeout on
    a link that is still up, so the hand check has a second question: a
    real switch to a network the session survives (a VPN coming up, a
    second interface appearing) must leave the session alone, and a real
    switch it does not survive must be back inside a couple of seconds
    instead of ten.
  - **How to run it, and what a dead watcher now looks like.** Attach a
    session with `-v` and change network. Every hint leaves a line —
    `acs: network changed: <old> → <new>` for one that counted, `acs:
    network hint: still on <nets> — not a change` for one that did not, and
    `acs: network: N bytes from the kernel, no address or interface
    message` where the `PF_ROUTE` filter rejected everything read. A change
    read at a moment the client could not use it adds `acs: network change
    not acted on — the next hint reports it again` (acs-0n8), which is the
    mid-handshake and rate-limited cases and not a failure. *No line at
    all* across a roam is the failure this check exists for: before
    acs-4i2 it was indistinguishable from a network that did not move.
- **A real host that needs `-i`, such as corello.** The container host proves
  `-i` passthrough; connecting to a work host installs acs there, which is
  the owner's call.

To run the automated part again: `scripts/e2e_ssh.sh` (add `--no-build` to
reuse `dist/`, which takes the suite from about a minute to about 20 s).
`--no-build` reuses `dist/` only if `dist/source.stamp` — written by
`cargo xtask dist`, a hash of the sources it built from — matches this tree,
so an edit made since the build is refused rather than silently tested
against the old binary (acs-gb4). A checkout with no `dist/` at all — a fresh
worktree — is built once instead: absent is not stale (acs-0pr). A `dist/`
holding no binary for this host is named and refused. `--allow-stale-dist`
says you mean it, and needs `--no-build` to mean anything.
