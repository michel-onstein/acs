//! Passive observer of terminal modes (DESIGN §6.4).
//!
//! Scans the output stream for the few sequences that switch terminal modes a
//! remote program should not leave behind — mouse reporting, bracketed paste,
//! the alternate screen, a hidden cursor, keyboard protocols, synchronized
//! output — and produces the resets for when the client leaves without the
//! program having cleaned up (detach, exit, abandoned reconnect) — and, for
//! ssh's prompt during a redial, the input modes off and back on again
//! ([`ModeObserver::prompt_reset`], DESIGN §5.2, acs-9t7p).
//!
//! It never modifies, delays or reorders the stream: the caller writes the
//! bytes to the terminal and hands the same bytes to [`ModeObserver::observe`].
//! It also knows where the stream is between sequences and characters
//! ([`ModeObserver::at_boundary`]), the only place the client may put a byte
//! of its own, the command-mode bell (DESIGN §6.1) — and, for a write that
//! cannot wait for one, how to step out of the sequence the stream is in and
//! back into it ([`ModeObserver::interrupt_sequence`],
//! [`ModeObserver::reopen_sequence`], DESIGN §7, acs-p4u).

use std::collections::BTreeMap;

/// DEC private modes worth resetting, with their power-on default.
const TRACKED: &[(u16, bool)] = &[
    (1, false),    // application cursor keys
    (25, true),    // cursor visible
    (47, false),   // alternate screen (old)
    (1047, false), // alternate screen
    (1049, false), // alternate screen + saved cursor
    (1000, false), // mouse: press/release
    (1002, false), // mouse: button motion
    (1003, false), // mouse: any motion
    (1004, false), // focus events
    (1005, false), // mouse: UTF-8 coordinates
    (1006, false), // mouse: SGR coordinates
    (1015, false), // mouse: urxvt coordinates
    (1016, false), // mouse: SGR pixel coordinates
    (2004, false), // bracketed paste
    (2026, false), // synchronized output
];

const ALT_SCREEN: &[u16] = &[1049, 1047, 47];

/// Where [`ModeObserver::observe_until`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// Between sequences and characters.
    Boundary,
    /// Right after the `;` that opens a window title.
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lex {
    Ground,
    Esc,
    Csi,
    /// OSC/DCS/APC/PM/SOS body; `esc` = previous byte was ESC.
    Str {
        esc: bool,
    },
}

#[derive(Default)]
pub struct ModeObserver {
    lex: Option<Lex>,
    seq: Vec<u8>,
    /// The CSI now being read was longer than `seq` keeps, so its bytes
    /// are no longer all here to write again ([`ModeObserver::reopen_sequence`]).
    seq_full: bool,
    /// DEC modes currently different from their default: mode → value.
    dec: BTreeMap<u16, bool>,
    /// Kitty keyboard flags pushed with `CSI > flags u` and not popped.
    kitty_depth: u32,
    /// Kitty flags set in place with `CSI = flags ; mode u`.
    kitty_set: bool,
    /// xterm modifyOtherKeys level; 0 is off.
    modify_other_keys: u32,
    /// Keypad application mode (`ESC =`).
    keypad_app: bool,
    /// A scroll region was set.
    scroll_region: bool,
    /// Continuation bytes still due for a UTF-8 character.
    utf8_left: u8,
    /// The bytes of that character seen so far.
    utf8: Vec<u8>,
    /// The body of the OSC string now being read, while it is one and no
    /// longer than [`TITLE_MAX`] (acs-r3m).
    osc: Option<Vec<u8>>,
    /// The window title the program last set (`OSC 0` or `OSC 2`), so it
    /// can be written again after a reconnect on a terminal without the
    /// xterm title stack (DESIGN §5.4).
    title: Option<Vec<u8>>,
    /// The byte just stepped was the `;` of an `OSC 0 ;` or `OSC 2 ;`: the
    /// title itself starts with the next one (acs-1ncw).
    title_opened: bool,
    /// The program's modes are switched off for a prompt of someone else's
    /// ([`ModeObserver::prompt_reset`]), and owed back.
    prompting: bool,
    /// That reset pushed a legacy entry onto the kitty keyboard stack,
    /// which a leave must pop too.
    prompt_kitty: bool,
    /// Where the stream was when it was stepped out of for someone else's
    /// output ([`ModeObserver::suspend_sequence`]), to be stepped back into
    /// when the program's stream carries on.
    held: Option<Box<Place>>,
}

/// The stream's place inside a sequence or a character: what
/// [`ModeObserver::suspend_sequence`] puts aside.
#[derive(Default)]
struct Place {
    lex: Option<Lex>,
    seq: Vec<u8>,
    seq_full: bool,
    utf8_left: u8,
    utf8: Vec<u8>,
    osc: Option<Vec<u8>>,
}

/// The longest OSC body kept for [`ModeObserver::title`]; a longer one is
/// not a title anyone reads, and is not remembered.
const TITLE_MAX: usize = 1024;

impl ModeObserver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything, e.g. after a fresh attach where the local terminal
    /// was cleared. The title goes too: it was another program's.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Forget where the stream was but keep the modes, after a resume that
    /// skipped output (a gap): the program is the same and still in its
    /// modes, but the next byte may start anywhere (acs-xk4).
    pub fn resync(&mut self) {
        self.held = None;
        self.take_place();
    }

    /// The stream's place, leaving it at a boundary.
    fn take_place(&mut self) -> Place {
        Place {
            lex: self.lex.take(),
            seq: std::mem::take(&mut self.seq),
            seq_full: std::mem::take(&mut self.seq_full),
            utf8_left: std::mem::take(&mut self.utf8_left),
            utf8: std::mem::take(&mut self.utf8),
            osc: self.osc.take(),
        }
    }

    /// Step out of the sequence the stream is in for output that is not
    /// the program's and does not carry it on — ssh's prompt during a
    /// redial (acs-2m14, DESIGN §5.2): the bytes that end it
    /// ([`ModeObserver::interrupt_sequence`]), with the place put aside, so
    /// the observer is at a boundary while the terminal is.
    /// [`ModeObserver::resume_sequence`] steps back in. Empty at a boundary,
    /// or when already stepped out.
    pub fn suspend_sequence(&mut self) -> Vec<u8> {
        if self.at_boundary() {
            return Vec::new();
        }
        let out = self.interrupt_sequence().to_vec();
        let place = self.take_place();
        self.held = Some(Box::new(place));
        out
    }

    /// Step back into what [`ModeObserver::suspend_sequence`] stepped out
    /// of, for the same program's stream carrying on: the bytes that open
    /// it again ([`ModeObserver::reopen_sequence`], empty where that cannot
    /// be done), with the place restored. Empty when nothing was held. A
    /// [`ModeObserver::resync`] or [`ModeObserver::clear`] forgets it.
    pub fn resume_sequence(&mut self) -> Vec<u8> {
        let Some(p) = self.held.take() else {
            return Vec::new();
        };
        let p = *p;
        self.lex = p.lex;
        self.seq = p.seq;
        self.seq_full = p.seq_full;
        self.utf8_left = p.utf8_left;
        self.utf8 = p.utf8;
        self.osc = p.osc;
        self.reopen_sequence().unwrap_or_default()
    }

    /// The window title the program last set with `OSC 0` or `OSC 2`, if
    /// any — control characters left out, so it can be written back as is.
    pub fn title(&self) -> Option<&[u8]> {
        self.title.as_deref()
    }

    /// True when the terminal is believed to be in its default state.
    pub fn is_clean(&self) -> bool {
        self.dec.is_empty()
            && self.kitty_depth == 0
            && !self.kitty_set
            && self.modify_other_keys == 0
            && !self.keypad_app
            && !self.scroll_region
    }

    pub fn observe(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.step(b);
        }
    }

    /// True between sequences and characters: a byte written here (a BEL)
    /// cannot end an OSC/DCS string early or split a UTF-8 character.
    pub fn at_boundary(&self) -> bool {
        self.lex.unwrap_or(Lex::Ground) == Lex::Ground && self.utf8_left == 0
    }

    /// Observe `bytes` up to the first stop: a boundary when `boundary`
    /// asks for one ([`ModeObserver::at_boundary`], checked before each
    /// byte, so 0 when already at one), or — with `titles` — just past the
    /// `ESC ] 0 ;` or `ESC ] 2 ;` that opens a window title, where a prefix
    /// goes (acs-1ncw). Returns how many bytes were observed and what
    /// stopped there; `None` when all were observed and nothing did.
    pub fn observe_until(
        &mut self,
        bytes: &[u8],
        boundary: bool,
        titles: bool,
    ) -> (usize, Option<Stop>) {
        let mut i = 0;
        loop {
            if boundary && self.at_boundary() {
                return (i, Some(Stop::Boundary));
            }
            let Some(&b) = bytes.get(i) else {
                return (i, None);
            };
            self.step(b);
            i += 1;
            if titles && self.title_opened {
                return (i, Some(Stop::Title));
            }
        }
    }

    /// Observe `bytes` up to the first boundary ([`ModeObserver::at_boundary`]);
    /// returns how many were observed to get there (0 if already at one), or
    /// `None` when all of them were and none came.
    pub fn observe_to_boundary(&mut self, bytes: &[u8]) -> Option<usize> {
        let mut i = 0;
        loop {
            if self.at_boundary() {
                return Some(i);
            }
            self.step(*bytes.get(i)?);
            i += 1;
        }
    }

    /// Bytes that end whatever the stream has left unfinished, for a write
    /// of acs's own that cannot wait for a boundary — the status line, the
    /// resets on the way out, the clear a reattach writes (DESIGN §7,
    /// acs-p4u). Empty at a boundary.
    ///
    /// `ESC \` (ST) is the one answer that works for every state: it is the
    /// defined terminator of an OSC, DCS, APC, PM or SOS string, and its ESC
    /// alone cancels a half-written CSI or character, since ESC starts a new
    /// sequence from any state. Written at a boundary it would be an ST with
    /// no string open, which terminals ignore — but it is not written there.
    pub fn interrupt_sequence(&self) -> &'static [u8] {
        match self.at_boundary() {
            true => b"",
            false => b"\x1b\\",
        }
    }

    /// Bytes that put the terminal back inside the sequence
    /// [`ModeObserver::interrupt_sequence`] ended, for a caller whose write
    /// is only passing through and whose stream carries on afterwards: the
    /// program's next byte then means what the program meant by it.
    ///
    /// `None` where acs cannot do that faithfully, and the rest of the
    /// sequence will be read as text:
    ///
    /// - an OSC/DCS/APC/PM/SOS string, whose body the terminal may already
    ///   have acted on (a DCS is passed through as it arrives, and ending
    ///   one dispatches what there is of it) — writing it again would do it
    ///   twice, which is worse than the junk;
    /// - a CSI longer than the 64 parameter bytes kept here, whose bytes are
    ///   no longer all known.
    pub fn reopen_sequence(&self) -> Option<Vec<u8>> {
        match self.lex.unwrap_or(Lex::Ground) {
            // Nothing open, or a character half read: its bytes have done
            // nothing yet, so writing them again costs only the replacement
            // character the interrupted one leaves behind.
            Lex::Ground => match self.utf8_left {
                0 => Some(Vec::new()),
                _ => Some(self.utf8.clone()),
            },
            Lex::Esc => Some(b"\x1b".to_vec()),
            Lex::Csi if !self.seq_full => {
                let mut out = b"\x1b[".to_vec();
                out.extend_from_slice(&self.seq);
                Some(out)
            }
            _ => None,
        }
    }

    /// An ESC starts a sequence: forget the one it interrupted, if any.
    fn start_seq(&mut self) {
        self.seq.clear();
        self.seq_full = false;
    }

    /// Lex the byte that follows an ESC.
    fn after_esc(&mut self, b: u8) -> Lex {
        match b {
            b'[' => Lex::Csi,
            b']' => {
                self.osc = Some(Vec::new());
                Lex::Str { esc: false }
            }
            b'P' | b'_' | b'^' | b'X' => {
                self.osc = None;
                Lex::Str { esc: false }
            }
            b'=' => {
                self.keypad_app = true;
                Lex::Ground
            }
            b'>' => {
                self.keypad_app = false;
                Lex::Ground
            }
            b'c' => {
                // RIS: full reset.
                self.clear();
                Lex::Ground
            }
            0x1b => Lex::Esc,
            _ => Lex::Ground,
        }
    }

    fn step(&mut self, b: u8) {
        self.title_opened = false;
        let lex = self.lex.unwrap_or(Lex::Ground);
        self.lex = Some(match lex {
            Lex::Ground => {
                match b {
                    0x80..=0xbf => {
                        if self.utf8_left > 0 {
                            self.utf8.push(b);
                        }
                        self.utf8_left = self.utf8_left.saturating_sub(1);
                    }
                    0xc2..=0xf4 => {
                        self.utf8_left = match b {
                            0xc2..=0xdf => 1,
                            0xe0..=0xef => 2,
                            _ => 3,
                        };
                        self.utf8.clear();
                        self.utf8.push(b);
                    }
                    _ => self.utf8_left = 0,
                }
                if b == 0x1b {
                    self.start_seq();
                    Lex::Esc
                } else {
                    Lex::Ground
                }
            }
            Lex::Esc => self.after_esc(b),
            Lex::Csi => {
                if (0x20..=0x3f).contains(&b) {
                    if self.seq.len() < 64 {
                        self.seq.push(b);
                    } else {
                        self.seq_full = true;
                    }
                    Lex::Csi
                } else if (0x40..=0x7e).contains(&b) {
                    let body = std::mem::take(&mut self.seq);
                    self.seq_full = false;
                    self.csi(&body, b);
                    Lex::Ground
                } else if b == 0x1b {
                    self.start_seq();
                    Lex::Esc
                } else {
                    // C0 controls inside CSI are executed; keep lexing.
                    Lex::Csi
                }
            }
            Lex::Str { esc } => match (esc, b) {
                (_, 0x07) | (true, b'\\') => {
                    self.end_osc();
                    Lex::Ground
                }
                // CAN and SUB abort the string, as in xterm, VTE and the
                // VT500 parser; no byte cap, sixel and kitty graphics are
                // legitimately megabytes.
                (_, 0x18 | 0x1a) => {
                    self.osc = None;
                    Lex::Ground
                }
                (_, 0x1b) => Lex::Str { esc: true },
                // ESC then anything but `\` or ESC aborts the string and the
                // byte is lexed as after any ESC. ESC ESC stays inside it:
                // tmux passthrough doubles its ESCs.
                (true, _) => {
                    self.osc = None;
                    self.start_seq();
                    self.after_esc(b)
                }
                _ => {
                    if let Some(body) = self.osc.as_mut() {
                        body.push(b);
                        self.title_opened = matches!(body.as_slice(), b"0;" | b"2;");
                        if body.len() > TITLE_MAX {
                            self.osc = None;
                        }
                    }
                    Lex::Str { esc: false }
                }
            },
        });
    }

    /// An OSC string ended: if it set the window title, remember it.
    fn end_osc(&mut self) {
        let Some(body) = self.osc.take() else {
            return;
        };
        if let Some(t) = body
            .strip_prefix(b"0;")
            .or_else(|| body.strip_prefix(b"2;"))
        {
            let t: Vec<u8> = t
                .iter()
                .copied()
                .filter(|&c| c >= 0x20 && c != 0x7f)
                .collect();
            self.title = Some(t);
        }
    }

    fn csi(&mut self, body: &[u8], fin: u8) {
        let Ok(body) = std::str::from_utf8(body) else {
            return;
        };
        let nums = |s: &str| -> Vec<u32> { s.split(';').map(|n| n.parse().unwrap_or(0)).collect() };
        match (body.as_bytes().first(), fin) {
            (Some(b'?'), b'h' | b'l') => {
                let on = fin == b'h';
                for m in nums(&body[1..]) {
                    let Ok(m) = u16::try_from(m) else { continue };
                    if let Some(&(_, default)) = TRACKED.iter().find(|(t, _)| *t == m) {
                        if on == default {
                            self.dec.remove(&m);
                        } else {
                            self.dec.insert(m, on);
                        }
                    }
                }
            }
            (Some(b'>'), b'u') => self.kitty_depth += 1,
            (Some(b'<'), b'u') => {
                let n = body[1..].parse().unwrap_or(1).max(1);
                self.kitty_depth = self.kitty_depth.saturating_sub(n);
            }
            (Some(b'='), b'u') => {
                let p = nums(&body[1..]);
                if self.kitty_depth == 0 {
                    self.kitty_set = p.first().copied().unwrap_or(0) != 0;
                }
            }
            (Some(b'>'), b'm') => {
                let p = nums(&body[1..]);
                if p.first() == Some(&4) {
                    self.modify_other_keys = p.get(1).copied().unwrap_or(0);
                }
            }
            (None | Some(b'0'..=b'9' | b';'), b'r') => {
                let p = nums(body);
                self.scroll_region = !(body.is_empty() || p.iter().all(|&n| n == 0));
            }
            _ => {}
        }
    }

    /// What a stream that does not carry on is left with (acs-p4u, acs-xk4):
    /// the open sequence ended ([`ModeObserver::interrupt_sequence`]), then
    /// every mode seen reset ([`ModeObserver::reset_sequence`]). Written on
    /// the way out and before another program's stream. Empty when neither
    /// has anything to do.
    pub fn leave_sequence(&self) -> Vec<u8> {
        let mut out = self.interrupt_sequence().to_vec();
        out.extend_from_slice(&self.reset_sequence());
        out
    }

    /// Bytes that return the terminal to its defaults for every mode seen.
    /// Empty when nothing needs resetting.
    pub fn reset_sequence(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.is_clean() {
            return out;
        }
        // The legacy entry a prompt pushed sits on top of the program's.
        let pushed = self.kitty_depth + u32::from(self.prompt_kitty);
        if pushed > 0 {
            out.extend_from_slice(format!("\x1b[<{pushed}u").as_bytes());
        }
        if self.kitty_set {
            out.extend_from_slice(b"\x1b[=0;1u");
        }
        if self.modify_other_keys != 0 {
            out.extend_from_slice(b"\x1b[>4;0m");
        }
        if self.keypad_app {
            out.extend_from_slice(b"\x1b>");
        }
        if self.scroll_region {
            out.extend_from_slice(b"\x1b[r");
        }
        let restore = |out: &mut Vec<u8>, m: u16| {
            let default = TRACKED
                .iter()
                .find(|(t, _)| *t == m)
                .map(|t| t.1)
                .unwrap_or(false);
            out.extend_from_slice(
                format!("\x1b[?{}{}", m, if default { 'h' } else { 'l' }).as_bytes(),
            );
        };
        for &m in self.dec.keys() {
            if !ALT_SCREEN.contains(&m) && m != 25 {
                restore(&mut out, m);
            }
        }
        // Leave the alternate screen last but one, so the resets above apply
        // to the screen the user returns to, then show the cursor.
        for &m in ALT_SCREEN {
            if self.dec.contains_key(&m) {
                restore(&mut out, m);
            }
        }
        if self.dec.contains_key(&25) {
            restore(&mut out, 25);
        }
        out.extend_from_slice(b"\x1b[0m");
        out
    }

    /// Bytes that switch off, for a prompt that is not the program's — ssh
    /// asking for a password or a key passphrase during a redial (acs-9t7p,
    /// DESIGN §5.2) — the modes that change what the keyboard and mouse
    /// send or hide what is typed: bracketed paste, mouse and focus
    /// reporting, the kitty keyboard flags, modifyOtherKeys, application
    /// cursor keys and keypad, a hidden cursor, synchronized output. A
    /// pasted password would otherwise reach ssh wrapped in paste markers.
    ///
    /// The alternate screen and a scroll region stay: leaving the one, or
    /// resetting the other (which homes the cursor), moves the prompt off
    /// the line the user is looking at, and neither can be put back
    /// without the program repainting. Attributes stay too, since they are
    /// not tracked and so could not be given back.
    ///
    /// Remembers that it did, so [`ModeObserver::prompt_restore`] can give
    /// the modes back and [`ModeObserver::reset_sequence`] still undoes
    /// everything. Empty when nothing is on, or it already ran.
    pub fn prompt_reset(&mut self) -> Vec<u8> {
        if self.prompting {
            return Vec::new();
        }
        let out = self.prompt_bytes(true);
        self.prompting = !out.is_empty();
        self.prompt_kitty = self.prompting && self.kitty_on();
        out
    }

    /// Bytes that turn back on what [`ModeObserver::prompt_reset`] turned
    /// off, for the same program once its stream carries on: the program
    /// set them once and will not set them again. Empty when no reset is
    /// owed.
    pub fn prompt_restore(&mut self) -> Vec<u8> {
        if !self.prompting {
            return Vec::new();
        }
        let out = self.prompt_bytes(false);
        self.prompting = false;
        self.prompt_kitty = false;
        out
    }

    fn kitty_on(&self) -> bool {
        self.kitty_depth > 0 || self.kitty_set
    }

    /// The prompt's modes off (`reset`) or back as the program had them.
    fn prompt_bytes(&self, reset: bool) -> Vec<u8> {
        let mut out = Vec::new();
        // A legacy entry pushed over the program's, and popped again: the
        // flags themselves need not be known to give them back.
        if self.kitty_on() {
            out.extend_from_slice(match reset {
                true => b"\x1b[>0u",
                false => b"\x1b[<u",
            });
        }
        if self.modify_other_keys != 0 {
            let level = if reset { 0 } else { self.modify_other_keys };
            out.extend_from_slice(format!("\x1b[>4;{level}m").as_bytes());
        }
        if self.keypad_app {
            out.extend_from_slice(match reset {
                true => b"\x1b>",
                false => b"\x1b=",
            });
        }
        for (&m, &on) in &self.dec {
            if ALT_SCREEN.contains(&m) {
                continue;
            }
            let set = on != reset;
            out.extend_from_slice(format!("\x1b[?{m}{}", if set { 'h' } else { 'l' }).as_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observe_split(stream: &[u8]) -> Vec<Vec<u8>> {
        let mut resets = Vec::new();
        for split in 0..=stream.len() {
            let mut o = ModeObserver::new();
            o.observe(&stream[..split]);
            o.observe(&stream[split..]);
            resets.push(o.reset_sequence());
        }
        resets
    }

    #[test]
    fn clean_stream_needs_no_reset() {
        let mut o = ModeObserver::new();
        o.observe(b"hello \x1b[1;31mred\x1b[0m \x1b]0;title\x07 \x1b[?1049h\x1b[?1049l");
        assert!(o.is_clean());
        assert!(o.reset_sequence().is_empty());
    }

    #[test]
    fn full_screen_tui_is_reset_in_order() {
        // What a vim/htop-like program turns on.
        let stream: &[u8] =
            b"\x1b[?1049h\x1b[?1h\x1b=\x1b[?25l\x1b[?1000;1002;1006h\x1b[?2004h\x1b[>1u\x1b[>4;2m\x1b[?1004h\x1b[5;20r";
        for (split, reset) in observe_split(stream).into_iter().enumerate() {
            assert_eq!(
                reset,
                b"\x1b[<1u\x1b[>4;0m\x1b>\x1b[r\x1b[?1l\x1b[?1000l\x1b[?1002l\x1b[?1004l\x1b[?1006l\x1b[?2004l\x1b[?1049l\x1b[?25h\x1b[0m",
                "split at {split}"
            );
        }
    }

    #[test]
    fn modes_turned_off_again_are_forgotten() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[?1000h\x1b[?25l\x1b[>1u\x1b[>1u\x1b[<u\x1b[?25h\x1b[?1000l");
        assert_eq!(o.reset_sequence(), b"\x1b[<1u\x1b[0m");
        o.observe(b"\x1b[<5u");
        assert!(o.is_clean());
    }

    #[test]
    fn sequences_inside_strings_are_ignored() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]2;[?1000h\x07\x1bP[?2004h\x1b\\");
        // The OSC ends at BEL; the DCS body swallows text that looks like a
        // sequence until ST. (An ESC inside would abort it, which
        // `can_sub_and_esc_x_abort_an_unterminated_string` covers.)
        assert!(
            o.is_clean(),
            "{:?}",
            String::from_utf8_lossy(&o.reset_sequence())
        );
    }

    #[test]
    fn can_sub_and_esc_x_abort_an_unterminated_string() {
        // Each leaves the string, so the stream is at a boundary and the
        // DECSET that follows is seen instead of swallowed.
        for (name, abort) in [("CAN", &b"\x18"[..]), ("SUB", b"\x1a"), ("ESC x", b"\x1bx")] {
            for opener in [&b"\x1b]0;t"[..], b"\x1bPq#0", b"\x1b_Gf=100"] {
                let mut o = ModeObserver::new();
                o.observe(opener);
                assert!(!o.at_boundary(), "{name}: inside the string");
                o.observe(abort);
                assert!(o.at_boundary(), "{name} after {opener:?}");
                o.observe(b"\x1b[?1000h");
                assert!(!o.is_clean(), "{name}: DECSET after the abort is seen");
            }
        }
    }

    #[test]
    fn esc_x_after_a_string_is_lexed_as_after_any_esc() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1bPq\x1b[?1000h");
        assert!(!o.is_clean(), "ESC [ aborts the DCS and opens a CSI");
    }

    #[test]
    fn a_doubled_esc_stays_inside_the_string() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1bPtmux;\x1b\x1b");
        assert!(!o.at_boundary(), "ESC ESC does not end the string");
        o.observe(b"\\");
        assert!(o.at_boundary(), "ESC ESC \\ still ends at ST");
    }

    #[test]
    fn an_aborted_title_is_not_remembered() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]2;gone\x18");
        assert!(o.at_boundary());
        assert!(o.is_clean());
    }

    #[test]
    fn boundaries_are_outside_sequences_strings_and_characters() {
        let at = |bytes: &[u8]| {
            let mut o = ModeObserver::new();
            o.observe(bytes);
            o.at_boundary()
        };
        assert!(at(b""));
        assert!(at(
            b"text \x1b[1m\x1b]0;t\x07\x1bP1$r\x1b\\\x1b=caf\xc3\xa9"
        ));
        for inside in [
            &b"\x1b"[..],
            b"\x1b[1;3",
            b"\x1b]0;title",
            b"\x1b]0;title\x1b",
            b"\x1bPq#0",
            b"\x1b_Gf=100",
            b"caf\xc3",
            b"\xe2\x82",
            b"\xf0\x9f\x98",
        ] {
            assert!(!at(inside), "{inside:?}");
        }
        // An ESC inside a UTF-8 character ends it.
        assert!(at(b"\xe2\x1b[m"));
    }

    #[test]
    fn observe_to_boundary_stops_where_the_string_ends() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]2;ti");
        // The rest of the title, its ST, then more output and another OSC.
        let rest: &[u8] = b"tle\x1b\\after\x1b]2;next";
        assert_eq!(o.observe_to_boundary(rest), Some(5));
        assert!(o.at_boundary());
        o.observe(&rest[5..]);
        assert!(!o.at_boundary());
        // Already at one: nothing to observe.
        let mut o = ModeObserver::new();
        assert_eq!(o.observe_to_boundary(b"abc"), Some(0));
        // None comes: everything was observed.
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]0;");
        assert_eq!(o.observe_to_boundary(b"a"), None);
        assert_eq!(o.observe_to_boundary(b"b\x07"), Some(2));
        // A BEL ends an OSC as ST does.
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]0;x");
        assert_eq!(o.observe_to_boundary(b"\x07z"), Some(1));
    }

    /// Regression (acs-xk4): after a gap the modes stay, for leave() to
    /// reset, but a sequence cut off by the gap is forgotten.
    #[test]
    fn resync_keeps_modes_and_drops_a_half_seen_sequence() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[?1049h\x1b[?1000h\x1b]0;half a tit");
        assert!(!o.at_boundary());
        o.resync();
        assert!(o.at_boundary());
        assert_eq!(o.reset_sequence(), b"\x1b[?1000l\x1b[?1049l\x1b[0m");
        // What follows is read from the ground, not as the old title.
        o.observe(b"\x1b[?2004h");
        assert!(o.reset_sequence().starts_with(b"\x1b[?1000l\x1b[?2004l"));
    }

    /// acs-p4u: what acs writes around a write of its own that cannot wait
    /// for a boundary. At a boundary there is nothing to write; inside a
    /// sequence, an ST ends it, and it is re-opened byte for byte where the
    /// terminal cannot have acted on it yet.
    #[test]
    fn a_sequence_is_ended_and_given_back() {
        let around = |bytes: &[u8]| {
            let mut o = ModeObserver::new();
            o.observe(bytes);
            (o.interrupt_sequence().to_vec(), o.reopen_sequence())
        };
        let ended = |give_back: &[u8]| (b"\x1b\\".to_vec(), Some(give_back.to_vec()));
        let open = (Vec::new(), Some(Vec::new()));
        // Nothing open: nothing written, either side.
        assert_eq!(around(b"plain \x1b[1;31m text"), open);
        // A CSI: its parameters and intermediates, in order, with the C0
        // controls the terminal has already executed left out.
        assert_eq!(around(b"\x1b[1;31"), ended(b"\x1b[1;31"));
        assert_eq!(around(b"\x1b[?1049"), ended(b"\x1b[?1049"));
        assert_eq!(around(b"\x1b[1;\r31"), ended(b"\x1b[1;31"));
        // A lone ESC, and an ESC that ended a CSI of its own.
        assert_eq!(around(b"\x1b"), ended(b"\x1b"));
        assert_eq!(around(b"\x1b[1;2\x1b"), ended(b"\x1b"));
        // A character half read: the bytes of it that came.
        assert_eq!(around("caf\u{e9}".as_bytes()), open);
        assert_eq!(around(b"caf\xc3"), ended(b"\xc3"));
        assert_eq!(around(b"\xf0\x9f\x98"), ended(b"\xf0\x9f\x98"));
        // A string: ended, never given back — the terminal may already
        // have acted on its body.
        for string in [
            &b"\x1b]2;half a tit"[..],
            b"\x1bPq#0;2;0;0;0",
            b"\x1b_Gf=100,a=T;AAAA",
            b"\x1b]2;title\x1b",
        ] {
            let (interrupt, reopen) = around(string);
            assert_eq!(interrupt, b"\x1b\\", "{string:?}");
            assert_eq!(reopen, None, "{string:?}");
        }
        // A CSI longer than the parameters kept here is no longer all
        // known, so it is not written again either.
        let long = format!("\x1b[{}", "1;".repeat(40));
        assert_eq!(around(long.as_bytes()), (b"\x1b\\".to_vec(), None));
        // And the sequence that fills it is forgotten when it ends.
        let mut o = ModeObserver::new();
        o.observe(long.as_bytes());
        o.observe(b"m\x1b[1;2");
        assert_eq!(o.reopen_sequence().unwrap(), b"\x1b[1;2");
    }

    /// acs-2m14: a sequence stepped out of for someone else's output is
    /// ended, the observer at a boundary meanwhile, and stepped back into
    /// as it was; a resync forgets it.
    #[test]
    fn a_suspended_sequence_is_stepped_back_into() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[1;2");
        assert_eq!(o.suspend_sequence(), b"\x1b\\");
        assert!(o.at_boundary());
        assert_eq!(o.interrupt_sequence(), b"");
        assert!(o.suspend_sequence().is_empty());
        assert_eq!(o.resume_sequence(), b"\x1b[1;2");
        assert!(!o.at_boundary());
        assert!(o.resume_sequence().is_empty());
        // The program's next byte finishes what it started.
        o.observe(b"h");
        assert!(o.at_boundary());
        // A string is ended and not written again, but still read to its end.
        o.observe(b"\x1b]2;half");
        assert_eq!(o.suspend_sequence(), b"\x1b\\");
        assert!(o.resume_sequence().is_empty());
        o.observe(b" a title\x07");
        assert_eq!(o.title(), Some(&b"half a title"[..]));
        // At a boundary there is nothing to step out of.
        assert!(o.suspend_sequence().is_empty());
        assert!(o.resume_sequence().is_empty());
        // A resync forgets the place.
        o.observe(b"\x1b[3");
        o.suspend_sequence();
        o.resync();
        assert!(o.resume_sequence().is_empty());
        assert!(o.at_boundary());
    }

    /// The bytes of a half-read character are forgotten with the rest of
    /// the stream's place in it (acs-xk4, acs-p4u).
    #[test]
    fn resync_forgets_a_half_read_character() {
        let mut o = ModeObserver::new();
        o.observe(b"caf\xc3");
        o.resync();
        assert!(o.at_boundary());
        assert_eq!(o.interrupt_sequence(), b"");
        assert_eq!(o.reopen_sequence().unwrap(), b"");
    }

    #[test]
    fn full_reset_clears_state() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[?1049h\x1b[?1000h\x1bc");
        assert!(o.is_clean());
    }

    #[test]
    fn kitty_set_in_place_and_modify_other_keys_off() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[=5;1u\x1b[>4;1m");
        assert_eq!(o.reset_sequence(), b"\x1b[=0;1u\x1b[>4;0m\x1b[0m");
        o.observe(b"\x1b[=0;1u\x1b[>4m");
        assert!(o.is_clean());
    }

    #[test]
    fn untracked_modes_are_ignored() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[?7l\x1b[?12h\x1b[4h\x1b[?99999h");
        assert!(o.is_clean());
    }

    /// acs-r3m: the last title the program set, by OSC 0 or 2 and with
    /// either terminator, is what a reconnect writes back.
    #[test]
    fn the_last_title_set_is_remembered() {
        let mut o = ModeObserver::new();
        assert_eq!(o.title(), None);
        o.observe(b"\x1b]2;vim main.rs\x07text");
        assert_eq!(o.title(), Some(&b"vim main.rs"[..]));
        // Split across reads, ended with ST, and set by OSC 0.
        let osc0 = b"\x1b]0;top - load\x1b\\";
        for split in 0..=osc0.len() {
            let mut o = ModeObserver::new();
            o.observe(&osc0[..split]);
            o.observe(&osc0[split..]);
            assert_eq!(o.title(), Some(&b"top - load"[..]), "split at {split}");
        }
        o.observe(osc0);
        assert_eq!(o.title(), Some(&b"top - load"[..]));
        // Other OSC strings and other string kinds are not titles.
        o.observe(b"\x1b]1;icon\x07\x1b]8;;http://x\x1b\\\x1bP2;q\x1b\\\x1b]7;file://h/\x07");
        assert_eq!(o.title(), Some(&b"top - load"[..]));
        // Control characters are not kept; an empty title is a title.
        o.observe(b"\x1b]2;a\x01b\x1b\\");
        assert_eq!(o.title(), Some(&b"ab"[..]));
        o.observe(b"\x1b]2;\x07");
        assert_eq!(o.title(), Some(&b""[..]));
    }

    /// `stream` with `prefix` after every title opening, fed in `frames`
    /// as [`ModeObserver::observe_until`] stops: what the client writes
    /// (acs-1ncw).
    fn prefixed(o: &mut ModeObserver, frames: &[&[u8]], prefix: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for frame in frames {
            let mut rest = *frame;
            loop {
                let (n, stop) = o.observe_until(rest, false, true);
                out.extend_from_slice(&rest[..n]);
                rest = &rest[n..];
                match stop {
                    Some(Stop::Title) => out.extend_from_slice(prefix),
                    Some(Stop::Boundary) => unreachable!("not asked for"),
                    None => break,
                }
            }
        }
        out
    }

    /// acs-1ncw: a stop right after `ESC ] 0 ;` and `ESC ] 2 ;`, however
    /// the frames split them, and nowhere else.
    #[test]
    fn observe_until_stops_where_a_title_opens() {
        let stream = b"a\x1b]2;vim\x07b\x1b]0;top\x1b\\c";
        let want = b"a\x1b]2;P vim\x07b\x1b]0;P top\x1b\\c";
        assert_eq!(prefixed(&mut ModeObserver::new(), &[stream], b"P "), want);
        for split in 0..=stream.len() {
            let (x, y) = stream.split_at(split);
            let mut o = ModeObserver::new();
            assert_eq!(prefixed(&mut o, &[x, y], b"P "), want, "split at {split}");
            // The title is remembered as the program wrote it.
            assert_eq!(o.title(), Some(&b"top"[..]), "split at {split}");
        }
        // Not the icon name, a hyperlink, a DCS, a title inside a CSI's
        // parameters, or `2;` in plain text.
        let others: &[u8] = b"\x1b]1;icon\x07\x1b]8;;u\x1b\\\x1bP2;q\x1b\\\x1b[2;3H 2; 0;";
        assert_eq!(prefixed(&mut ModeObserver::new(), &[others], b"P "), others);
        // A title the stream skipped into (a resync) is not opened again,
        // and an empty title is still prefixed.
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]2");
        o.resync();
        assert_eq!(
            prefixed(&mut o, &[b";x\x07\x1b]2;\x07"], b"P"),
            b";x\x07\x1b]2;P\x07"
        );
        // Without `titles`, nothing stops.
        let mut o = ModeObserver::new();
        assert_eq!(o.observe_until(stream, false, false), (stream.len(), None));
        // A boundary comes first when it is asked for.
        let mut o = ModeObserver::new();
        assert_eq!(
            o.observe_until(b"\x1b]2;t", true, true),
            (0, Some(Stop::Boundary))
        );
        o.observe(b"\x1b]");
        assert_eq!(
            o.observe_until(b"2;t\x07x", true, true),
            (2, Some(Stop::Title))
        );
        assert_eq!(
            o.observe_until(b"t\x07x", true, true),
            (2, Some(Stop::Boundary))
        );
    }

    #[test]
    fn a_title_survives_resync_but_not_a_clear_or_an_overlong_string() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b]2;shell\x07");
        // Half a title when the stream skipped is not a title.
        o.observe(b"\x1b]2;half");
        o.resync();
        o.observe(b"\x07");
        assert_eq!(o.title(), Some(&b"shell"[..]));
        let mut long = b"\x1b]2;".to_vec();
        long.extend(std::iter::repeat(b'x').take(TITLE_MAX + 1));
        long.push(0x07);
        o.observe(&long);
        assert_eq!(o.title(), Some(&b"shell"[..]));
        o.clear();
        assert_eq!(o.title(), None);
    }

    /// Regression (acs-9t7p): a prompt during a redial gets the input modes
    /// off — bracketed paste above all, or a pasted password reaches ssh
    /// inside the paste markers — and the program gets them back after.
    #[test]
    fn a_prompt_turns_the_input_modes_off_and_gives_them_back() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?1004h\x1b[?1h\x1b=\x1b[?25l");
        let off = o.prompt_reset();
        assert_eq!(
            String::from_utf8_lossy(&off),
            "\x1b>\x1b[?1l\x1b[?25h\x1b[?1000l\x1b[?1004l\x1b[?1006l\x1b[?2004l"
        );
        // Once only: a second hand-over in the same outage writes nothing.
        assert!(o.prompt_reset().is_empty());
        let on = o.prompt_restore();
        assert_eq!(
            String::from_utf8_lossy(&on),
            "\x1b=\x1b[?1h\x1b[?25l\x1b[?1000h\x1b[?1004h\x1b[?1006h\x1b[?2004h"
        );
        assert!(o.prompt_restore().is_empty());
        // The modes are still the program's, for the leave.
        assert!(o.reset_sequence().starts_with(b"\x1b>\x1b[?1l"));
    }

    /// acs-9t7p: the alternate screen and a scroll region are left as
    /// they are for the prompt, and a clean terminal needs nothing.
    #[test]
    fn a_prompt_keeps_the_screen_and_a_clean_terminal_needs_nothing() {
        let mut o = ModeObserver::new();
        assert!(o.prompt_reset().is_empty());
        assert!(o.prompt_restore().is_empty());
        o.observe(b"\x1b[?1049h\x1b[2;20r");
        assert!(o.prompt_reset().is_empty());
        o.observe(b"\x1b[?2004h");
        assert_eq!(o.prompt_reset(), b"\x1b[?2004l");
        assert_eq!(o.prompt_restore(), b"\x1b[?2004h");
    }

    /// acs-9t7p: the kitty flags are covered by a legacy entry of their
    /// own and uncovered after, so their values need not be known; a leave
    /// in between pops that entry too. modifyOtherKeys comes back at the
    /// level the program chose.
    #[test]
    fn a_prompt_covers_the_keyboard_protocols() {
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[>5u\x1b[>4;2m");
        assert_eq!(o.prompt_reset(), b"\x1b[>0u\x1b[>4;0m");
        assert_eq!(o.reset_sequence(), b"\x1b[<2u\x1b[>4;0m\x1b[0m");
        assert_eq!(o.prompt_restore(), b"\x1b[<u\x1b[>4;2m");
        assert_eq!(o.reset_sequence(), b"\x1b[<1u\x1b[>4;0m\x1b[0m");
        // Set in place, with nothing pushed: still covered by a push.
        let mut o = ModeObserver::new();
        o.observe(b"\x1b[=1;1u");
        assert_eq!(o.prompt_reset(), b"\x1b[>0u");
        assert_eq!(o.reset_sequence(), b"\x1b[<1u\x1b[=0;1u\x1b[0m");
        // A clear (another program) forgets the debt with the modes.
        o.clear();
        assert!(o.prompt_restore().is_empty());
    }
}
