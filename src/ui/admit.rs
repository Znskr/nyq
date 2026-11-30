//! Which terminal events may answer an approval or a question.
//!
//! The caller passes the instant the bytes were read. That instant is taken
//! before the screen lock, so a redraw cannot look like a gap in the input.
//! A bracketed-paste end is not a boundary: crossterm stops a paste at an
//! embedded end marker, and the tail stays paste across any later gap. A burst
//! on a terminal that never emits paste events latches the same way. Quiet
//! time does not end either latch: a paste split by a stall would otherwise
//! arrive as a lone confirmation.
//!
//! Recovery cannot be a fixed key chord. On a terminal every chord is just
//! bytes, and a paste can contain those bytes (for example `ESC` + `a`, which
//! crossterm decodes as Alt+A). A lone Ctrl/Alt chord therefore only starts
//! recovery. It must be isolated before and after [`DELIBERATE_HOLD`]; then
//! the prompt is redrawn with a random recovery code. Only characters typed
//! after that redraw count, and the final character must also stay isolated
//! for the hold window before the latch clears. The random code did not exist
//! when the paste bytes were chosen, so the paste cannot contain the required
//! answer except by blind luck.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Keys this close, or already queued together, are one burst.
pub const BURST_WINDOW: Duration = Duration::from_millis(8);

/// A lone approval or recovery key is held this long. Another key before it
/// elapses is a drip, and neither key answers the prompt.
pub const DELIBERATE_HOLD: Duration = Duration::from_millis(350);

/// One event plus when it was read.
#[derive(Clone, Debug)]
pub struct Stamp {
    pub at: Instant,
    /// Other events already waiting with this one when it was read.
    pub pending: usize,
}

/// What the terminal produced.
#[derive(Clone, Debug)]
pub enum Incoming {
    Key(KeyEvent),
    /// A bracketed paste. The tail after it is never promoted by a timer.
    Paste,
}

/// What the input loop should do with one event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Not a keypress. `text` may be inserted as a paste when no prompt is open.
    Paste { text: Option<String> },
    /// Deliver to the normal key handler.
    Live(KeyEvent),
    /// An approval key waiting to see whether a drip follows.
    Hold { until: Instant },
    /// A recovery key waiting for a quiet window. It is never delivered.
    Recovery { until: Instant },
    /// Consume the event without inserting or delivering it.
    Ignore,
}

/// A state change the input loop must show on screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// The first recovery chord stayed isolated; show this random code.
    ShowRecovery { code: String },
    /// Recovery completed; paste/burst latches are clear.
    Recovered,
}

/// The multi-phase recovery gesture. Every transition happens only after the
/// input has been quiet for [`DELIBERATE_HOLD`], and any burst or paste restarts
/// it. The code exists only after the first phase, so it is a challenge rather
/// than a fixed string a paste can contain.
#[derive(Clone, Debug)]
enum Recovery {
    /// The first Ctrl/Alt chord is waiting for a quiet window.
    Chord { until: Instant },
    /// The random code is on screen; this many characters are correct.
    Code { code: String, progress: usize },
    /// The final code character is waiting for a quiet window.
    CodeHold { until: Instant },
}

/// Remembers a paste tail, a burst latch, a drip and recovery state.
#[derive(Debug)]
pub struct Gate {
    paste_tail: bool,
    latched: bool,
    last_at: Option<Instant>,
    ready_at: Option<Instant>,
    held: Option<(KeyEvent, Instant)>,
    recovery: Option<Recovery>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Gate {
    pub fn new() -> Self {
        Self {
            paste_tail: false,
            latched: false,
            last_at: None,
            ready_at: None,
            held: None,
            recovery: None,
        }
    }

    /// The prompt is on screen and any input that was already buffered has
    /// been discarded. A paste that is already open stays open: the new
    /// prompt does not turn its tail into keypresses.
    pub fn arm(&mut self, at: Instant) {
        self.ready_at = Some(at);
        self.latched = false;
        self.held = None;
        self.recovery = None;
    }

    pub fn held_until(&self) -> Option<Instant> {
        self.held.map(|(_, until)| until)
    }

    pub fn push(&mut self, stamp: Stamp, incoming: Incoming, shield: bool) -> Decision {
        if self.held.take().is_some() && shield {
            self.latched = true;
        }
        let burst = stamp.pending > 0
            || self
                .last_at
                .is_some_and(|t| stamp.at.saturating_duration_since(t) < BURST_WINDOW);
        match incoming {
            Incoming::Paste => {
                self.paste_tail = true;
                self.recovery = None;
                self.last_at = Some(stamp.at);
                if shield {
                    self.latched = true;
                }
                Decision::Paste { text: None }
            }
            Incoming::Key(key) => self.on_key(stamp, key, shield, burst),
        }
    }

    /// Advance timers while the input buffer is quiet.
    ///
    /// Quiet time never clears a paste tail or burst latch by itself. It only
    /// advances the explicit recovery gesture: first the isolated chord, then
    /// the isolated final character of the random code shown after that chord.
    pub fn settle(&mut self, now: Instant) -> Option<Effect> {
        match self.recovery {
            Some(Recovery::Chord { until }) if now >= until => {
                let code = recovery_code();
                self.recovery = Some(Recovery::Code {
                    code: code.clone(),
                    progress: 0,
                });
                Some(Effect::ShowRecovery { code })
            }
            Some(Recovery::CodeHold { until }) if now >= until => {
                self.recovery = None;
                self.paste_tail = false;
                self.latched = false;
                Some(Effect::Recovered)
            }
            _ => None,
        }
    }

    /// Deliver a held approval key once the drip window has passed with the
    /// buffer still quiet. Returns nothing if another event latched the prompt
    /// or a paste tail is still open.
    pub fn release(&mut self, now: Instant) -> Option<KeyEvent> {
        let (key, until) = self.held?;
        if now < until || self.latched || self.paste_tail {
            return None;
        }
        self.held = None;
        Some(key)
    }

    /// Whether this key can start recovery: one event, not in a burst, after
    /// the prompt was drawn, and at least one hold window after the last key
    /// that arrived after that prompt. The after-side of the isolation window
    /// is enforced by [`Recovery::Chord`].
    fn recovery_quiet(&self, at: Instant) -> bool {
        let Some(ready) = self.ready_at else {
            return false;
        };
        if at <= ready {
            return false;
        }
        match self.last_at {
            Some(last) if last > ready => at.saturating_duration_since(last) >= DELIBERATE_HOLD,
            _ => true,
        }
    }

    fn begin_recovery(&mut self, at: Instant) -> Decision {
        let until = at + DELIBERATE_HOLD;
        self.recovery = Some(Recovery::Chord { until });
        Decision::Recovery { until }
    }

    /// Consume a key while recovery is active. `None` means the key broke the
    /// recovery gesture; the caller then treats it by the normal paste rules.
    /// Correct isolated code characters are consumed here and never reach the
    /// editor, the recorder, or the approval handler.
    fn recovery_key(&mut self, stamp: &Stamp, key: &KeyEvent, isolated: bool) -> Option<Decision> {
        let state = self.recovery.take()?;
        let Recovery::Code { code, progress } = state else {
            // A key during either quiet-validation window means the previous
            // key was not isolated. Recovery is already cancelled by `take`.
            return None;
        };
        if !isolated {
            return None;
        }
        let matched = recovery_char(key).is_some_and(|c| code.as_bytes().get(progress) == Some(&c));
        let progress = if matched { progress + 1 } else { 0 };
        if progress == code.len() {
            let until = stamp.at + DELIBERATE_HOLD;
            self.recovery = Some(Recovery::CodeHold { until });
            Some(Decision::Recovery { until })
        } else {
            self.recovery = Some(Recovery::Code { code, progress });
            Some(Decision::Ignore)
        }
    }

    fn on_key(&mut self, stamp: Stamp, key: KeyEvent, shield: bool, burst: bool) -> Decision {
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let isolated = stamp.pending == 0 && !burst;
        let recovery_isolated = isolated && self.recovery_quiet(stamp.at);
        self.last_at = Some(stamp.at);

        // Esc and Ctrl-C/D always keep their denial meaning, including while
        // recovery is in progress.
        if is_cancel(&key) && isolated {
            self.recovery = None;
            return Decision::Live(key);
        }

        // A recovery challenge consumes only isolated post-redraw characters.
        // Everything else cancels that attempt and falls through as paste.
        if self.recovery.is_some() {
            if let Some(decision) = self.recovery_key(&stamp, &key, isolated) {
                return decision;
            }
        }

        if self.paste_tail {
            // A gap never ends the tail. A Ctrl/Alt chord can start the
            // recovery challenge, but it does not clear anything by itself:
            // the same byte sequence can occur inside pasted text.
            if chord && recovery_isolated {
                return self.begin_recovery(stamp.at);
            }
            return Decision::Paste {
                text: paste_text(&key),
            };
        }
        if burst {
            if shield {
                self.latched = true;
            }
            return Decision::Paste {
                text: paste_text(&key),
            };
        }
        if shield && self.ready_at.is_none_or(|ready| stamp.at <= ready) {
            return Decision::Paste { text: None };
        }
        if shield && self.latched {
            if chord && recovery_isolated {
                return self.begin_recovery(stamp.at);
            }
            return Decision::Paste {
                text: paste_text(&key),
            };
        }
        if shield && is_confirm(&key) {
            let until = stamp.at + DELIBERATE_HOLD;
            self.held = Some((key, until));
            return Decision::Hold { until };
        }
        Decision::Live(key)
    }
}

fn recovery_code() -> String {
    // Six letters give over 300 million equally likely challenges. Modulo
    // bias is irrelevant here: this is a UI anti-paste challenge, not a key.
    uuid::Uuid::new_v4()
        .into_bytes()
        .into_iter()
        .take(6)
        .map(|b| (b'a' + b % 26) as char)
        .collect()
}

fn recovery_char(key: &KeyEvent) -> Option<u8> {
    if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Char(c) if c.is_ascii_alphabetic() => Some(c.to_ascii_lowercase() as u8),
        _ => None,
    }
}

fn is_cancel(key: &KeyEvent) -> bool {
    if key.code == KeyCode::Esc && key.modifiers.is_empty() {
        return true;
    }
    let ctrl =
        key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT);
    ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d'))
}

fn is_confirm(key: &KeyEvent) -> bool {
    if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
        return false;
    }
    match key.code {
        KeyCode::Enter => key.modifiers.is_empty(),
        KeyCode::Char(c) => {
            matches!(
                c,
                'y' | 'Y' | 'a' | 'A' | 's' | 'S' | 'l' | 'L' | 'n' | 'N' | '1'..='9'
            )
        }
        _ => false,
    }
}

fn paste_text(key: &KeyEvent) -> Option<String> {
    let without_shift = key.modifiers - KeyModifiers::SHIFT;
    match key.code {
        KeyCode::Char(c) if without_shift.is_empty() && !c.is_control() => Some(c.to_string()),
        KeyCode::Enter if key.modifiers.is_empty() => Some("\n".into()),
        KeyCode::Tab if key.modifiers.is_empty() => Some("\t".into()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn alt(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    fn at(base: Instant, ms: u64, pending: usize) -> Stamp {
        Stamp {
            at: base + Duration::from_millis(ms),
            pending,
        }
    }

    fn isolated(
        gate: &mut Gate,
        base: Instant,
        ms: u64,
        event: KeyEvent,
        shield: bool,
    ) -> Decision {
        gate.push(at(base, ms, 0), Incoming::Key(event), shield)
    }

    /// Complete the random recovery challenge after an isolated Alt chord at
    /// `chord_ms`; returns the time at which the gate reports recovery.
    fn recover(gate: &mut Gate, base: Instant, chord_ms: u64) -> Instant {
        let chord = isolated(gate, base, chord_ms, alt('a'), true);
        assert!(matches!(chord, Decision::Recovery { .. }), "{chord:?}");
        let shown_ms = chord_ms + DELIBERATE_HOLD.as_millis() as u64 + 1;
        let shown_at = base + Duration::from_millis(shown_ms);
        let Some(Effect::ShowRecovery { code }) = gate.settle(shown_at) else {
            panic!("recovery code was not shown");
        };
        let mut at_ms = shown_ms;
        for (i, c) in code.bytes().enumerate() {
            at_ms += 30;
            let decision = isolated(gate, base, at_ms, key(c as char), true);
            if i + 1 == code.len() {
                assert!(
                    matches!(decision, Decision::Recovery { .. }),
                    "{decision:?}"
                );
            } else {
                assert!(matches!(decision, Decision::Ignore), "{decision:?}");
            }
        }
        let done_at =
            base + Duration::from_millis(at_ms) + DELIBERATE_HOLD + Duration::from_millis(1);
        assert!(matches!(gate.settle(done_at), Some(Effect::Recovered)));
        done_at
    }

    #[test]
    fn burst_without_bracketed_paste_does_not_approve() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let mut answered = false;
        for (i, ch) in ['y', 'e', 's'].into_iter().enumerate() {
            let decision = gate.push(at(base, 1 + i as u64, 1), Incoming::Key(key(ch)), true);
            answered |= matches!(decision, Decision::Live(_) | Decision::Hold { .. });
        }
        assert!(!answered);
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn windows_burst_does_not_approve() {
        // Windows has no bracketed paste. A burst used to rewrite only Enter
        // and Tab, and only when no approval was open, so a pasted `y` approved.
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let yes = gate.push(at(base, 5, 2), Incoming::Key(key('y')), true);
        let enter = gate.push(
            at(base, 6, 2),
            Incoming::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            true,
        );
        assert!(matches!(yes, Decision::Paste { .. }));
        assert!(matches!(enter, Decision::Paste { .. }));
        assert!(gate.release(base + DELIBERATE_HOLD).is_none());
    }

    #[test]
    fn slow_drip_does_not_approve() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let first = gate.push(at(base, 20, 0), Incoming::Key(key('y')), true);
        assert!(matches!(first, Decision::Hold { .. }));
        // Slower than the burst window and slower than the old 75ms paste tail,
        // still inside the hold.
        let second = gate.push(at(base, 20 + 80, 0), Incoming::Key(key('e')), true);
        assert!(matches!(second, Decision::Paste { .. }));
        let third = gate.push(at(base, 20 + 160, 0), Incoming::Key(key('s')), true);
        assert!(matches!(third, Decision::Paste { .. }));
        assert!(gate
            .release(base + Duration::from_millis(20 + 160 + 400))
            .is_none());
    }

    #[test]
    fn embedded_paste_end_stays_paste_across_a_gap() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let pasted = gate.push(at(base, 1, 0), Incoming::Paste, true);
        assert!(matches!(pasted, Decision::Paste { text: None }));
        let yes = gate.push(at(base, 1 + 500, 0), Incoming::Key(key('y')), true);
        assert!(
            matches!(yes, Decision::Paste { .. }),
            "a gap after an embedded paste-end promoted the tail"
        );
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn pasted_modifier_chord_then_y_does_not_approve() {
        // The R37 sequence: paste burst, a quiet gap, a lone Alt chord that
        // pasted bytes can encode as ESC+a, another gap, then y. The chord may
        // start recovery but must not clear the latch; y is still paste.
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        gate.push(at(base, 1, 0), Incoming::Paste, true);
        let chord = isolated(&mut gate, base, 500, alt('a'), true);
        assert!(matches!(chord, Decision::Recovery { .. }), "{chord:?}");
        let yes = isolated(&mut gate, base, 900, key('y'), true);
        assert!(
            matches!(yes, Decision::Paste { .. }),
            "an escape-sequence Alt chord cleared the paste latch: {yes:?}"
        );
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn burst_modifier_chord_keeps_the_latch() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        for (i, ch) in ['x', 'y'].into_iter().enumerate() {
            gate.push(at(base, 1 + i as u64, 1), Incoming::Key(key(ch)), true);
        }
        let chord = gate.push(at(base, 3, 1), Incoming::Key(alt('a')), true);
        assert!(matches!(chord, Decision::Paste { .. }), "{chord:?}");
        let yes = isolated(&mut gate, base, 900, key('y'), true);
        assert!(matches!(yes, Decision::Paste { .. }), "{yes:?}");
        assert!(gate.release(base + Duration::from_secs(2)).is_none());
    }

    #[test]
    fn read_timestamp_is_the_gap_not_when_the_event_is_handled() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let _ = gate.push(at(base, 10, 0), Incoming::Key(key('y')), true);
        // Handling is delayed (the screen lock). The stored read times are 1ms apart.
        std::thread::sleep(Duration::from_millis(30));
        let second = gate.push(at(base, 11, 0), Incoming::Key(key('a')), true);
        assert!(
            matches!(second, Decision::Paste { .. }),
            "the gap was measured from handling time"
        );
    }

    #[test]
    fn a_lone_key_after_the_prompt_is_deliberate() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        let early = gate.push(at(base, 0, 0), Incoming::Key(key('y')), true);
        assert!(matches!(early, Decision::Paste { text: None }));
        let held = gate.push(at(base, 40, 0), Incoming::Key(key('y')), true);
        assert!(matches!(held, Decision::Hold { .. }));
        let now = base + Duration::from_millis(40) + DELIBERATE_HOLD;
        assert_eq!(gate.release(now).unwrap().code, KeyCode::Char('y'));
    }

    #[test]
    fn a_quiet_gap_does_not_end_a_burst_latch() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        assert!(matches!(
            gate.push(at(base, 20, 0), Incoming::Key(key('y')), true),
            Decision::Hold { .. }
        ));
        assert!(matches!(
            gate.push(at(base, 100, 0), Incoming::Key(key('e')), true),
            Decision::Paste { .. }
        ));
        assert!(gate.release(base + Duration::from_millis(500)).is_none());
        gate.settle(base + Duration::from_millis(100) + DELIBERATE_HOLD);
        assert!(
            matches!(
                gate.push(at(base, 500, 0), Incoming::Key(key('y')), true),
                Decision::Paste { .. }
            ),
            "a lone y after a quiet gap approved a latched prompt"
        );
        assert!(gate
            .release(base + Duration::from_millis(500) + DELIBERATE_HOLD)
            .is_none());
    }

    /// A paste with no bracketed-paste markers: a burst, a stall, then the
    /// trailing confirmation key by itself. The stall is not a new gesture.
    #[test]
    fn a_paste_split_by_a_gap_does_not_approve() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        for (i, ch) in ['r', 'm', ' ', '-', 'r', 'f'].into_iter().enumerate() {
            let decision = gate.push(at(base, i as u64, 1), Incoming::Key(key(ch)), true);
            assert!(matches!(decision, Decision::Paste { .. }));
        }
        let gap = DELIBERATE_HOLD + Duration::from_millis(50);
        gate.settle(base + gap);
        let yes = gate.push(
            Stamp {
                at: base + gap + Duration::from_millis(20),
                pending: 0,
            },
            Incoming::Key(key('y')),
            true,
        );
        assert!(
            matches!(yes, Decision::Paste { .. }),
            "a y split off a paste by a gap was a confirmation"
        );
        assert!(gate.release(base + gap + DELIBERATE_HOLD).is_none());

        // Recovery is possible, but only through the random post-redraw code.
        // The last paste-like key was at gap+20, so start the chord one full
        // hold window later.
        let chord_ms = gap.as_millis() as u64 + 20 + DELIBERATE_HOLD.as_millis() as u64 + 1;
        let recovered_at = recover(&mut gate, base, chord_ms);
        let yes_ms = (recovered_at - base).as_millis() as u64 + 30;
        let held = isolated(&mut gate, base, yes_ms, key('y'), true);
        assert!(matches!(held, Decision::Hold { .. }), "{held:?}");
    }

    #[test]
    fn random_recovery_code_ends_the_tail_and_a_later_key_can_approve() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        gate.push(at(base, 1, 0), Incoming::Paste, true);
        let recovered_at = recover(&mut gate, base, 500);
        let yes_ms = (recovered_at - base).as_millis() as u64 + 30;
        let held = isolated(&mut gate, base, yes_ms, key('y'), true);
        assert!(matches!(held, Decision::Hold { .. }), "{held:?}");
    }

    #[test]
    fn a_wrong_or_burst_recovery_character_does_not_clear_the_latch() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        gate.push(at(base, 1, 0), Incoming::Paste, true);
        let chord = isolated(&mut gate, base, 500, alt('a'), true);
        assert!(matches!(chord, Decision::Recovery { .. }));
        let shown = base + Duration::from_millis(500) + DELIBERATE_HOLD;
        let Some(Effect::ShowRecovery { code }) = gate.settle(shown) else {
            panic!("recovery code was not shown");
        };
        let wrong = if code.as_bytes()[0] == b'z' { 'y' } else { 'z' };
        let wrong_at = shown + Duration::from_millis(30);
        let decision = gate.push(
            Stamp {
                at: wrong_at,
                pending: 0,
            },
            Incoming::Key(key(wrong)),
            true,
        );
        assert!(matches!(decision, Decision::Ignore));
        let correct_at = wrong_at + Duration::from_millis(30);
        let first = gate.push(
            Stamp {
                at: correct_at,
                pending: 0,
            },
            Incoming::Key(key(code.as_bytes()[0] as char)),
            true,
        );
        assert!(matches!(first, Decision::Ignore), "{first:?}");
        let burst_at = correct_at + Duration::from_millis(1);
        let bursted = gate.push(
            Stamp {
                at: burst_at,
                pending: 1,
            },
            Incoming::Key(key(code.as_bytes()[1] as char)),
            true,
        );
        assert!(matches!(bursted, Decision::Paste { .. }), "{bursted:?}");
        let yes = gate.push(
            Stamp {
                at: burst_at + DELIBERATE_HOLD + Duration::from_millis(1),
                pending: 0,
            },
            Incoming::Key(key('y')),
            true,
        );
        assert!(matches!(yes, Decision::Paste { .. }), "{yes:?}");
    }
}
