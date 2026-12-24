//! "rift needs you" signals. Turns on local models are long, so people switch
//! to another window; when a turn ends or a prompt starts waiting on an
//! answer, the TUI rings the terminal bell and posts an OSC 9 desktop
//! notification.
//!
//! Two pure pieces carry the logic and the tests:
//! - [`should_notify`] decides. By default (`"notify": "auto"`) only while the
//!   terminal has *reported* losing focus, so a terminal that never reports
//!   focus stays silent rather than ringing at someone who is watching.
//! - [`sequence`] builds the bytes. They are written raw to the terminal, so
//!   the text is fixed strings plus at most the sanitized project folder
//!   name: nothing from the model or from file contents ever reaches it.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use rift_core::config::NotifyMode;

/// Input this recent means someone is at the keyboard: under `"always"` a
/// turn that ends (or a prompt that appears) this soon after a key press is
/// not worth a bell, unless the terminal has said it lost focus since.
pub const ATTENDED_WINDOW: Duration = Duration::from_secs(5);

/// Longest notification text, in characters (the fixed strings are far
/// shorter; this bounds the project label and any future caller).
const MAX_TEXT_CHARS: usize = 100;

/// Longest project label, in characters.
const MAX_LABEL_CHARS: usize = 32;

/// Whether the terminal window showing rift has focus, as far as the
/// terminal has told us (focus reporting, `CSI ? 1004 h`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TermFocus {
    /// No focus report seen yet. Many terminals never send one, so this is
    /// treated like `Focused`: the user may well be watching.
    #[default]
    Unknown,
    Focused,
    Unfocused,
}

/// What the notification is about. Each maps to one fixed string — the only
/// text, besides the project label, that is ever written to the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// A turn ended with an answer.
    TurnDone,
    /// A turn ended in an error before the model produced anything.
    TurnFailed,
    /// A turn was cancelled.
    TurnStopped,
    /// A slash command finished (`/swarm`, `/compact`, …).
    CommandDone,
    /// A `/loop` hit its run cap and was stopped.
    LoopStopped,
    /// A write/edit/bash approval prompt is waiting.
    Approval,
    /// An `ask_user` question is waiting.
    Question,
    /// A project trust prompt (MCP server, hook, plugin) is waiting.
    Trust,
    /// `rift swarm`: the race (and its judge, if any) is finished.
    RaceDone,
}

impl Reason {
    fn text(self) -> &'static str {
        match self {
            Reason::TurnDone => "turn finished",
            Reason::TurnFailed => "turn failed",
            Reason::TurnStopped => "turn stopped",
            Reason::CommandDone => "command finished",
            Reason::LoopStopped => "loop stopped",
            Reason::Approval => "waiting for approval",
            Reason::Question => "waiting for your answer",
            Reason::Trust => "waiting for a trust decision",
            Reason::RaceDone => "swarm race finished",
        }
    }
}

/// Should an event notify, given the configured mode, the last focus state
/// the terminal reported, and how long ago the user last pressed a key in
/// this terminal (`None` = never)?
pub fn should_notify(mode: NotifyMode, focus: TermFocus, since_input: Option<Duration>) -> bool {
    match mode {
        NotifyMode::Off => false,
        // Only on evidence that the user is elsewhere. `Unknown` stays
        // silent: never ring at someone who may be looking at the screen.
        NotifyMode::Auto => focus == TermFocus::Unfocused,
        // Regardless of focus — but a turn that finishes moments after the
        // user's own key press needs no bell while they are still here.
        NotifyMode::Always => {
            focus == TermFocus::Unfocused || since_input.is_none_or(|idle| idle >= ATTENDED_WINDOW)
        }
    }
}

/// The project folder name, reduced to characters that are safe to write raw
/// to a terminal: letters, digits, space and `-_.` only. Control characters,
/// escape-sequence punctuation (`;`, `\`, `]`…) and invisible formatting
/// characters (bidi overrides, zero-width joiners) are dropped. May be empty.
pub fn project_label(cwd: &Path) -> String {
    let name = cwd
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    sanitize_label(&name)
}

fn sanitize_label(name: &str) -> String {
    let kept: String = name
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))
        .take(MAX_LABEL_CHARS)
        .collect();
    kept.trim().to_string()
}

/// The notification text for a reason: `rift: turn finished (myproject)`.
/// Always starts with the literal `rift` — see [`osc9`] for why that matters.
pub fn message(reason: Reason, label: &str) -> String {
    let label = sanitize_label(label);
    if label.is_empty() {
        format!("rift: {}", reason.text())
    } else {
        format!("rift: {} ({label})", reason.text())
    }
}

/// OSC 9, the iTerm2 "post a notification" sequence that kitty, WezTerm and
/// Ghostty also implement: `ESC ] 9 ; <text> BEL`.
///
/// OSC 9 is overloaded. ConEmu defined numeric sub-commands under the same
/// number — `9;4;<state>;<progress>` is the progress bar Windows Terminal,
/// iTerm2 and Ghostty draw, `9;9;<path>` sets the working directory, and
/// ConEmu itself goes as far as `9;7;<cmd>` (run a process). Terminals tell
/// the two uses apart by whether the payload starts with `<number>;`, so the
/// payload built here must never be parseable that way. Three guarantees:
/// - it starts with a letter (`rift: ` is prepended to anything that does
///   not), so its first field is never a number;
/// - it contains no `;` at all, so there is no second field either;
/// - it contains no control characters, so nothing can end the sequence
///   early (BEL, ESC, C1 ST) and start another one.
///
/// A terminal that implements only the sub-commands (Windows Terminal) or no
/// OSC 9 at all ignores the sequence; the bell is the portable part.
pub fn osc9(text: &str) -> String {
    let mut clean: String = text
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| if c == ';' { ',' } else { c })
        .take(MAX_TEXT_CHARS)
        .collect();
    if !clean.starts_with(|c: char| c.is_ascii_alphabetic()) {
        clean = format!("rift: {clean}");
    }
    format!("\x1b]9;{}\x07", clean.trim_end())
}

/// Wrap an escape sequence so tmux hands it to the outer terminal instead of
/// swallowing it: `ESC P tmux; <sequence with every ESC doubled> ESC \`.
/// tmux 3.3+ only honors this with `allow-passthrough on`; otherwise it
/// drops the whole thing, which is harmless.
pub fn tmux_passthrough(seq: &str) -> String {
    format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b"))
}

/// Everything written to the terminal for one notification: the OSC 9
/// desktop notification, then BEL. Inside tmux the OSC is wrapped for
/// passthrough; the bell is not — tmux handles a pane's bell itself (window
/// flag, `bell-action`) and forwards it to the outer terminal.
pub fn sequence(text: &str, tmux: bool) -> String {
    let osc = osc9(text);
    let osc = if tmux { tmux_passthrough(&osc) } else { osc };
    format!("{osc}\x07")
}

/// Running inside tmux? (`$TMUX` is set by tmux for every pane.)
fn in_tmux() -> bool {
    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty())
}

/// Does the terminal interpret escape sequences at all? Everywhere except a
/// legacy Windows console without virtual-terminal processing — the same
/// probe crossterm uses before it writes an ANSI code there.
fn takes_escape_sequences() -> bool {
    #[cfg(windows)]
    {
        ratatui::crossterm::ansi_support::supports_ansi()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// What to write for a rendered notification: all of it, or — on a console
/// that would print an OSC as literal text over the TUI — only the bell,
/// which every console understands.
fn terminal_bytes(seq: &str, escapes: bool) -> &str {
    if escapes {
        seq
    } else {
        "\x07"
    }
}

/// Write a rendered notification ([`sequence`]) to the terminal. Failures
/// are ignored: a notification is never worth an error.
pub fn emit(out: &mut impl std::io::Write, seq: &str) {
    let _ = out.write_all(terminal_bytes(seq, takes_escape_sequences()).as_bytes());
    let _ = out.flush();
}

#[derive(Debug, Clone, Copy, Default)]
struct Shared {
    mode: NotifyMode,
    focus: TermFocus,
}

/// The notification setting plus the last focus state the terminal reported.
/// Shared between the UI loop (tracks focus, fires notifications) and the
/// command task (`/config` shows both; `/config reload` swaps the mode).
#[derive(Debug, Clone, Default)]
pub struct NotifyHandle(Arc<Mutex<Shared>>);

impl NotifyHandle {
    pub fn new(mode: NotifyMode) -> Self {
        Self(Arc::new(Mutex::new(Shared {
            mode,
            focus: TermFocus::Unknown,
        })))
    }

    // Two plain `Copy` fields: a panic elsewhere can't leave them half
    // written, so a poisoned lock is still safe to read through.
    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn mode(&self) -> NotifyMode {
        self.lock().mode
    }

    pub fn set_mode(&self, mode: NotifyMode) {
        self.lock().mode = mode;
    }

    pub fn focus(&self) -> TermFocus {
        self.lock().focus
    }

    fn set_focus(&self, focus: TermFocus) {
        self.lock().focus = focus;
    }

    /// One line for `/config`: the mode, and under `auto` whether this
    /// terminal has shown it can report focus — the one thing that explains
    /// "why did nothing ring?".
    pub fn describe(&self) -> String {
        let Shared { mode, focus } = *self.lock();
        match (mode, focus) {
            (NotifyMode::Off, _) => "notifications off".into(),
            (NotifyMode::Always, _) => {
                "notifications always (bell + OSC 9 when a turn ends or rift is waiting on you)"
                    .into()
            }
            (NotifyMode::Auto, TermFocus::Unknown) => {
                "notifications auto — this terminal has not reported a focus change yet; if it \
                 never does, nothing fires (set \"notify\": \"always\" in the user config)"
                    .into()
            }
            (NotifyMode::Auto, _) => {
                "notifications auto (bell + OSC 9 while this terminal is unfocused)".into()
            }
        }
    }
}

/// UI-side notification state: focus tracking, the last key press, and the
/// one pending request the event loop drains each iteration.
#[derive(Debug)]
pub struct Notifier {
    shared: NotifyHandle,
    last_input: Option<Instant>,
    pending: Option<Reason>,
    label: String,
    tmux: bool,
}

impl Notifier {
    pub fn new(shared: NotifyHandle, cwd: &Path) -> Self {
        Self {
            shared,
            last_input: None,
            pending: None,
            label: project_label(cwd),
            tmux: in_tmux(),
        }
    }

    /// Does the current mode need the terminal's focus reports at all?
    pub fn wants_focus_reports(&self) -> bool {
        self.shared.mode() != NotifyMode::Off
    }

    /// The terminal reported gaining (`true`) or losing focus.
    pub fn focus_changed(&mut self, gained: bool) {
        self.shared.set_focus(if gained {
            TermFocus::Focused
        } else {
            TermFocus::Unfocused
        });
    }

    /// The user pressed a key or pasted. Besides timestamping it, this
    /// repairs a stale "unfocused": keys only reach a focused terminal, so a
    /// missed focus-gained report (tmux reattach, a terminal that only sends
    /// the losing half) must not leave rift ringing at someone typing in it.
    pub fn user_input(&mut self, now: Instant) {
        self.last_input = Some(now);
        if self.shared.focus() == TermFocus::Unfocused {
            self.shared.set_focus(TermFocus::Focused);
        }
    }

    /// Ask for a notification. At most one is pending: requests landing in
    /// the same event-loop iteration collapse into the latest.
    pub fn request(&mut self, reason: Reason) {
        self.pending = Some(reason);
    }

    /// Take the pending request, if any, and decide: `Some(reason)` means
    /// "write [`Notifier::render`] to the terminal now". The request is
    /// consumed either way, so a suppressed one never fires late.
    pub fn poll(&mut self, now: Instant) -> Option<Reason> {
        let reason = self.pending.take()?;
        let since_input = self.last_input.map(|t| now.saturating_duration_since(t));
        should_notify(self.shared.mode(), self.shared.focus(), since_input).then_some(reason)
    }

    /// The bytes to write for a notification.
    pub fn render(&self, reason: Reason) -> String {
        sequence(&message(reason, &self.label), self.tmux)
    }
}

/// Notifications for the y/N trust prompts that run on the plain terminal
/// before the TUI exists (project MCP servers, hooks, plugin tools).
///
/// Nothing reads terminal events yet, so focus is unknown — which keeps
/// `"auto"` silent here by its own rule. Under `"always"` the launch itself
/// counts as the user's first input and each answer as the next: a prompt
/// reached within [`ATTENDED_WINDOW`] of either needs no bell, one reached
/// after a slow startup (an unreachable server timing out) does.
#[derive(Debug)]
pub struct Startup {
    mode: NotifyMode,
    last_input: std::cell::Cell<Instant>,
    label: String,
}

impl Startup {
    /// Create this as early in startup as the config allows: its clock is
    /// what "since the user launched rift" is measured from.
    pub fn new(mode: NotifyMode, cwd: &Path) -> Self {
        Self {
            mode,
            last_input: std::cell::Cell::new(Instant::now()),
            label: project_label(cwd),
        }
    }

    /// A startup prompt is on screen and about to block on stdin. Writes to
    /// stderr, where those prompts go — and only when stderr is the
    /// terminal, so a redirected log never collects escape sequences.
    pub fn prompt_waiting(&self) {
        use std::io::IsTerminal;
        let since_input = Some(self.last_input.get().elapsed());
        if !should_notify(self.mode, TermFocus::Unknown, since_input) {
            return;
        }
        let mut err = std::io::stderr();
        if !err.is_terminal() {
            return;
        }
        let text = message(Reason::Trust, &self.label);
        emit(&mut err, &sequence(&text, in_tmux()));
    }

    /// The user answered a startup prompt: they are here, so the next
    /// prompt in the same batch stays quiet.
    pub fn answered(&self) {
        self.last_input.set(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG_AGO: Option<Duration> = Some(Duration::from_secs(600));
    const JUST_NOW: Option<Duration> = Some(Duration::from_secs(1));

    #[test]
    fn off_never_notifies() {
        for focus in [TermFocus::Unknown, TermFocus::Focused, TermFocus::Unfocused] {
            for since in [None, JUST_NOW, LONG_AGO] {
                assert!(!should_notify(NotifyMode::Off, focus, since), "{focus:?}");
            }
        }
    }

    #[test]
    fn auto_notifies_only_once_the_terminal_reported_losing_focus() {
        for since in [None, JUST_NOW, LONG_AGO] {
            // A terminal that never reports focus stays silent, however long
            // the user has been idle: they may be reading the screen.
            assert!(!should_notify(NotifyMode::Auto, TermFocus::Unknown, since));
            assert!(!should_notify(NotifyMode::Auto, TermFocus::Focused, since));
            // Reported away: notify, even if the last key was a moment ago
            // (Enter, then straight to another window).
            assert!(should_notify(NotifyMode::Auto, TermFocus::Unfocused, since));
        }
    }

    #[test]
    fn always_notifies_except_right_after_the_users_own_input() {
        for focus in [TermFocus::Unknown, TermFocus::Focused] {
            assert!(should_notify(NotifyMode::Always, focus, LONG_AGO));
            assert!(should_notify(NotifyMode::Always, focus, None));
            // The "turn finished almost instantly while focused" case.
            assert!(!should_notify(NotifyMode::Always, focus, JUST_NOW));
        }
        // The window's edge counts as away.
        assert!(should_notify(
            NotifyMode::Always,
            TermFocus::Focused,
            Some(ATTENDED_WINDOW)
        ));
        // Known to be elsewhere: recency of the last key doesn't matter.
        for since in [None, JUST_NOW, LONG_AGO] {
            assert!(should_notify(
                NotifyMode::Always,
                TermFocus::Unfocused,
                since
            ));
        }
    }

    #[test]
    fn messages_are_fixed_strings_plus_the_label() {
        assert_eq!(message(Reason::TurnDone, ""), "rift: turn finished");
        assert_eq!(
            message(Reason::Approval, "my-app"),
            "rift: waiting for approval (my-app)"
        );
        // Every reason yields a non-empty, control-free, semicolon-free line
        // that starts with the product name.
        for reason in [
            Reason::TurnDone,
            Reason::TurnFailed,
            Reason::TurnStopped,
            Reason::CommandDone,
            Reason::LoopStopped,
            Reason::Approval,
            Reason::Question,
            Reason::Trust,
            Reason::RaceDone,
        ] {
            let m = message(reason, "proj");
            assert!(m.starts_with("rift: "), "{m}");
            assert!(m.ends_with(" (proj)"), "{m}");
            assert!(!m.contains(';') && !m.chars().any(char::is_control), "{m}");
        }
    }

    #[test]
    fn project_label_keeps_only_safe_characters() {
        assert_eq!(sanitize_label("my-app_v2.1"), "my-app_v2.1");
        assert_eq!(sanitize_label("Mes Projets"), "Mes Projets");
        // Non-ASCII letters survive; they are not escape-sequence material.
        assert_eq!(sanitize_label("проект-日本"), "проект-日本");
        // An escape sequence smuggled into a directory name loses every
        // character that could make it one: ESC, BEL, `]`, `;`, `\`.
        assert_eq!(
            sanitize_label("evil\x1b]52;c;aGk=\x07\x1b\\name"),
            "evil52caGkname"
        );
        // A name shaped like a ConEmu sub-command keeps only its digits.
        assert_eq!(sanitize_label("4;3;50"), "4350");
        // Newlines, tabs, C1 controls (U+009C is ST), bidi overrides and
        // zero-width characters are all dropped.
        assert_eq!(
            sanitize_label("a\nb\tc\u{9c}d\u{202e}e\u{200b}f\u{7f}"),
            "abcdef"
        );
        // Capped, and whitespace-only collapses to empty.
        assert_eq!(sanitize_label(&"x".repeat(200)).len(), MAX_LABEL_CHARS);
        assert_eq!(sanitize_label("   "), "");
        assert_eq!(sanitize_label(""), "");
        // From a path: the last component only.
        assert_eq!(project_label(Path::new("/home/me/src/rift")), "rift");
        assert_eq!(project_label(Path::new("/")), "");
        // The label is sanitized again on the way into a message.
        assert_eq!(
            message(Reason::TurnDone, "a;b\x07"),
            "rift: turn finished (ab)"
        );
    }

    #[test]
    fn osc9_is_the_iterm2_notification_form() {
        assert_eq!(
            osc9("rift: turn finished"),
            "\x1b]9;rift: turn finished\x07"
        );
    }

    /// The payload between `ESC ] 9 ;` and the closing BEL.
    fn payload(seq: &str) -> &str {
        seq.strip_prefix("\x1b]9;")
            .and_then(|s| s.strip_suffix('\x07'))
            .expect("a well-formed OSC 9")
    }

    /// Would a terminal that implements the ConEmu sub-commands (Windows
    /// Terminal's `9;4` progress and `9;9` cwd, ConEmu's `9;1`…`9;12`) read
    /// this payload as one? They all key on a leading `<number>;`.
    fn reads_as_conemu_subcommand(payload: &str) -> bool {
        payload
            .split_once(';')
            .is_some_and(|(first, _)| first.trim().parse::<u32>().is_ok())
    }

    #[test]
    fn osc9_text_is_never_a_progress_or_other_conemu_subcommand() {
        // The check itself recognizes the real thing.
        assert!(reads_as_conemu_subcommand("4;1;50"));
        assert!(reads_as_conemu_subcommand("9;C:\\Users"));
        // Text that IS a sub-command — progress bar, set-cwd, ConEmu's "run a
        // process" — comes out as inert notification text.
        for hostile in [
            "4;1;50",
            "4;3",
            "9;C:\\Windows",
            "7;calc.exe",
            "12",
            " 4;2;99",
        ] {
            let seq = osc9(hostile);
            let p = payload(&seq);
            assert!(!reads_as_conemu_subcommand(p), "{hostile:?} -> {p:?}");
            assert!(!p.contains(';'), "{hostile:?} -> {p:?}");
            assert!(p.starts_with("rift: "), "{hostile:?} -> {p:?}");
        }
        assert_eq!(osc9("4;1;50"), "\x1b]9;rift: 4,1,50\x07");
        // Every real message, with the most hostile label, stays inert too.
        for reason in [Reason::TurnDone, Reason::Approval, Reason::Question] {
            let seq = osc9(&message(reason, "4;3;50"));
            let p = payload(&seq);
            assert!(!reads_as_conemu_subcommand(p), "{p:?}");
            assert!(p.starts_with("rift: "), "{p:?}");
        }
    }

    #[test]
    fn osc9_text_cannot_terminate_the_sequence_or_start_another() {
        // BEL and ESC \ (ST) would end the OSC early; ESC would start a new
        // sequence (here: an OSC 52 clipboard write); U+009C is the C1 ST.
        let seq = osc9("rift: a\x07b\x1b\\c\x1b]52;c;aGk=\x07d\u{9c}e\r\nf");
        let p = payload(&seq);
        assert_eq!(p, "rift: ab\\c]52,c,aGk=def");
        assert!(!p.chars().any(char::is_control));
        // Exactly one ESC (the introducer) and one BEL (the terminator).
        assert_eq!(seq.matches('\x1b').count(), 1);
        assert_eq!(seq.matches('\x07').count(), 1);
        // Bounded, and empty input still yields a valid sequence.
        assert!(payload(&osc9(&"x".repeat(5000))).chars().count() <= MAX_TEXT_CHARS);
        assert_eq!(osc9(""), "\x1b]9;rift:\x07");
    }

    #[test]
    fn sequence_is_osc9_then_bell() {
        assert_eq!(
            sequence("rift: turn finished", false),
            "\x1b]9;rift: turn finished\x07\x07"
        );
    }

    #[test]
    fn tmux_wraps_the_osc_for_passthrough_and_leaves_the_bell_bare() {
        // The documented form: DCS, `tmux;`, the sequence with ESC doubled,
        // then ST.
        assert_eq!(
            tmux_passthrough("\x1b]9;hi\x07"),
            "\x1bPtmux;\x1b\x1b]9;hi\x07\x1b\\"
        );
        assert_eq!(
            sequence("rift: waiting for approval", true),
            "\x1bPtmux;\x1b\x1b]9;rift: waiting for approval\x07\x1b\\\x07"
        );
        // The bell sits outside the wrapper so tmux sees it as the pane's
        // own bell.
        let seq = sequence("rift: turn finished", true);
        assert!(seq.ends_with("\x1b\\\x07"));
    }

    #[test]
    fn notifier_fires_once_per_request_and_only_when_away() {
        let t0 = Instant::now();
        let mut n = Notifier::new(NotifyHandle::new(NotifyMode::Auto), Path::new("/src/demo"));
        // Nothing requested: nothing to do.
        assert_eq!(n.poll(t0), None);
        // Focus never reported: the request is consumed silently.
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), None);
        // Reported away: fires exactly once.
        n.focus_changed(false);
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), Some(Reason::TurnDone));
        assert_eq!(n.poll(t0), None);
        // Two requests before the loop drains them: one notification, the
        // latest.
        n.request(Reason::TurnDone);
        n.request(Reason::Approval);
        assert_eq!(n.poll(t0), Some(Reason::Approval));
        assert_eq!(n.poll(t0), None);
        // Back at the terminal: silent again.
        n.focus_changed(true);
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), None);
        // A request suppressed while focused does not fire later when the
        // user leaves.
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), None);
        n.focus_changed(false);
        assert_eq!(n.poll(t0), None);
    }

    #[test]
    fn a_key_press_repairs_a_stale_unfocused_state() {
        let t0 = Instant::now();
        let handle = NotifyHandle::new(NotifyMode::Auto);
        let mut n = Notifier::new(handle.clone(), Path::new("."));
        n.focus_changed(false);
        assert_eq!(handle.focus(), TermFocus::Unfocused);
        // The focus-gained report never arrived, but the user is typing.
        n.user_input(t0);
        assert_eq!(handle.focus(), TermFocus::Focused);
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0 + Duration::from_secs(60)), None);
        // A key press alone never claims the terminal reports focus.
        let handle = NotifyHandle::new(NotifyMode::Auto);
        let mut n = Notifier::new(handle.clone(), Path::new("."));
        n.user_input(t0);
        assert_eq!(handle.focus(), TermFocus::Unknown);
    }

    #[test]
    fn always_mode_skips_what_finishes_right_after_a_key_press() {
        let t0 = Instant::now();
        let mut n = Notifier::new(NotifyHandle::new(NotifyMode::Always), Path::new("."));
        n.user_input(t0);
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0 + Duration::from_secs(1)), None);
        n.request(Reason::TurnDone);
        assert_eq!(
            n.poll(t0 + ATTENDED_WINDOW + Duration::from_secs(1)),
            Some(Reason::TurnDone)
        );
        // Known to be away: recency doesn't matter.
        n.user_input(t0);
        n.focus_changed(false);
        n.request(Reason::Question);
        assert_eq!(
            n.poll(t0 + Duration::from_millis(10)),
            Some(Reason::Question)
        );
    }

    #[test]
    fn mode_changes_through_the_shared_handle_apply_live() {
        let t0 = Instant::now();
        let handle = NotifyHandle::new(NotifyMode::Auto);
        let mut n = Notifier::new(handle.clone(), Path::new("."));
        assert!(n.wants_focus_reports());
        n.focus_changed(false);
        // `/config reload` turned notifications off…
        handle.set_mode(NotifyMode::Off);
        assert!(!n.wants_focus_reports());
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), None);
        // …and back on.
        handle.set_mode(NotifyMode::Auto);
        n.request(Reason::TurnDone);
        assert_eq!(n.poll(t0), Some(Reason::TurnDone));
    }

    #[test]
    fn describe_explains_a_silent_auto_mode() {
        let handle = NotifyHandle::new(NotifyMode::Auto);
        assert!(handle.describe().contains("has not reported"));
        let mut n = Notifier::new(handle.clone(), Path::new("."));
        n.focus_changed(false);
        assert!(!handle.describe().contains("has not reported"));
        assert!(handle.describe().starts_with("notifications auto"));
        handle.set_mode(NotifyMode::Off);
        assert_eq!(handle.describe(), "notifications off");
        handle.set_mode(NotifyMode::Always);
        assert!(handle.describe().starts_with("notifications always"));
    }

    #[test]
    fn render_carries_the_project_label_and_nothing_else() {
        let n = Notifier::new(
            NotifyHandle::default(),
            Path::new("/src/we\x1b]0;pwned\x07ird"),
        );
        let seq = n.render(Reason::TurnDone);
        assert!(seq.contains("rift: turn finished (we0pwnedird)"), "{seq:?}");
        // Whatever the environment (tmux or not), the only BELs are the OSC
        // terminator and the bell itself.
        assert_eq!(seq.matches('\x07').count(), 2, "{seq:?}");
    }

    #[test]
    fn a_console_without_escape_support_gets_only_the_bell() {
        let seq = sequence("rift: turn finished", false);
        assert_eq!(terminal_bytes(&seq, true), seq);
        assert_eq!(terminal_bytes(&seq, false), "\x07");
        // emit writes one or the other, whole, and nothing else.
        let mut out = Vec::new();
        emit(&mut out, &seq);
        assert!(out == seq.as_bytes() || out == b"\x07", "{out:?}");
    }
}
