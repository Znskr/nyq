//! Which terminal events may answer an approval or a question.
//!
//! The caller passes the instant the bytes were read. That instant is taken
//! before the screen lock, so a redraw cannot look like a gap in the input.
//! A bracketed-paste end is not a boundary: crossterm stops a paste at an
//! embedded end marker, and the tail stays paste across any later gap until
//! the user presses a modifier chord on an empty buffer. A burst on a
//! terminal that never emits paste events latches the same way. Quiet time
//! does not end that latch: a paste split by a stall would otherwise arrive
//! as a lone confirmation. The latch stays for the life of the modal. A lone
//! Ctrl or Alt chord is the signal that ends it.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Keys this close, or already queued together, are one burst.
pub const BURST_WINDOW: Duration = Duration::from_millis(8);

/// A lone approval key is held this long. Another key before it elapses is a
/// drip, and neither key answers the prompt.
pub const DELIBERATE_HOLD: Duration = Duration::from_millis(350);

/// One event plus when it was read.
#[derive(Clone, Debug)]
pub struct Stamp {
    pub at: Instant,
    /// Other events already waiting behind this one when it was read.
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
}

/// Remembers a paste tail and a drip across events.
#[derive(Debug)]
pub struct Gate {
    paste_tail: bool,
    latched: bool,
    last_at: Option<Instant>,
    ready_at: Option<Instant>,
    held: Option<(KeyEvent, Instant)>,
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
        }
    }

    /// The prompt is on screen and any input that was already buffered has
    /// been discarded. A paste that is already open stays open: the new
    /// prompt does not turn its tail into keypresses.
    pub fn arm(&mut self, at: Instant) {
        self.ready_at = Some(at);
        self.latched = false;
        self.held = None;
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
                self.last_at = Some(stamp.at);
                if shield {
                    self.latched = true;
                }
                Decision::Paste { text: None }
            }
            Incoming::Key(key) => self.on_key(stamp, key, shield, burst),
        }
    }

    /// The input buffer has been quiet since the last byte.
    ///
    /// Quiet time does not clear the burst latch or a paste tail. A stall
    /// longer than [`DELIBERATE_HOLD`] is how a paste arrives in two pieces
    /// on a terminal that has no bracketed paste, and the trailing `y` would
    /// approve if the latch ended here. The latch stays for the life of the
    /// modal. A lone Ctrl or Alt chord ends it.
    pub fn settle(&mut self, _now: Instant) {}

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

    fn on_key(&mut self, stamp: Stamp, key: KeyEvent, shield: bool, burst: bool) -> Decision {
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.paste_tail {
            self.last_at = Some(stamp.at);
            // A gap never ends the tail. Esc still denies. Any other modifier
            // chord, read alone, is the user and ends the tail.
            if is_cancel(&key) && stamp.pending == 0 && !burst {
                return Decision::Live(key);
            }
            if chord && stamp.pending == 0 && !burst {
                self.paste_tail = false;
                self.latched = false;
                return Decision::Live(key);
            }
            return Decision::Paste {
                text: paste_text(&key),
            };
        }
        if burst {
            self.last_at = Some(stamp.at);
            if shield {
                self.latched = true;
            }
            return Decision::Paste {
                text: paste_text(&key),
            };
        }
        self.last_at = Some(stamp.at);
        if shield && self.ready_at.is_none_or(|ready| stamp.at <= ready) {
            if is_cancel(&key) && stamp.pending == 0 {
                return Decision::Live(key);
            }
            return Decision::Paste { text: None };
        }
        if shield && self.latched {
            if is_cancel(&key) && stamp.pending == 0 {
                return Decision::Live(key);
            }
            if chord && stamp.pending == 0 {
                self.latched = false;
                return Decision::Live(key);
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
        if chord && stamp.pending == 0 {
            self.latched = false;
        }
        Decision::Live(key)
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

    fn at(base: Instant, ms: u64, pending: usize) -> Stamp {
        Stamp {
            at: base + Duration::from_millis(ms),
            pending,
        }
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
        // A lone modifier is not something that paste emits. It ends the latch,
        // and the next lone confirmation key can then be held.
        let alt = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT);
        let chord = gate.push(
            Stamp {
                at: base + gap + Duration::from_millis(40),
                pending: 0,
            },
            Incoming::Key(alt),
            true,
        );
        assert!(matches!(chord, Decision::Live(_)));
        let held = gate.push(
            Stamp {
                at: base + gap + Duration::from_millis(80),
                pending: 0,
            },
            Incoming::Key(key('y')),
            true,
        );
        assert!(matches!(held, Decision::Hold { .. }));
    }

    #[test]
    fn a_modifier_chord_ends_the_tail_and_a_later_key_can_approve() {
        let mut gate = Gate::new();
        let base = Instant::now();
        gate.arm(base);
        gate.push(at(base, 1, 0), Incoming::Paste, true);
        let alt = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT);
        let chord = gate.push(at(base, 50, 0), Incoming::Key(alt), true);
        assert!(matches!(chord, Decision::Live(_)));
        let held = gate.push(at(base, 80, 0), Incoming::Key(key('y')), true);
        assert!(matches!(held, Decision::Hold { .. }));
    }
}
