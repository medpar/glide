//! Ctrl pressed three times on the computer's own keyboard ends the remote
//! session, so whoever is at the computer can take it back without seeing the
//! screen. Only quick taps count: a held Ctrl (a shortcut, Ctrl and the mouse
//! wheel) or any other key in between starts the count again.

use std::time::{Duration, Instant};

/// The three taps fall within this time, first to last.
const WITHIN: Duration = Duration::from_secs(2);
/// The longest press that still counts as a tap.
const TAP: Duration = Duration::from_millis(500);

#[derive(Default)]
pub struct CtrlTaps {
    /// When Ctrl went down, while it's held.
    down_at: Option<Instant>,
    /// Another key went down while Ctrl was held: a shortcut, not a tap.
    chord: bool,
    taps: Vec<Instant>,
}

impl CtrlTaps {
    /// A key pressed (`down`) or released on the computer's own keyboard.
    /// True when it completes the third tap.
    pub fn key(&mut self, ctrl: bool, down: bool, now: Instant) -> bool {
        if !ctrl {
            if down {
                self.taps.clear();
                self.chord |= self.down_at.is_some();
            }
            return false;
        }
        if down {
            // A held key repeats its key-down: only the first one counts.
            if self.down_at.is_none() {
                self.down_at = Some(now);
                self.chord = false;
            }
            return false;
        }
        let Some(at) = self.down_at.take() else { return false };
        if self.chord || now.duration_since(at) > TAP {
            self.taps.clear();
            return false;
        }
        self.taps.retain(|t| now.duration_since(*t) <= WITHIN);
        self.taps.push(now);
        if self.taps.len() < 3 {
            return false;
        }
        self.taps.clear();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(start: Instant, n: u64) -> Instant {
        start + Duration::from_millis(n)
    }

    /// Ctrl taps at these times (pressed for 80 ms each): when the gesture fired.
    fn taps(t: &mut CtrlTaps, start: Instant, at: &[u64]) -> Vec<bool> {
        at.iter()
            .map(|&a| {
                assert!(!t.key(true, true, ms(start, a)));
                t.key(true, false, ms(start, a + 80))
            })
            .collect()
    }

    #[test]
    fn three_quick_taps_end_the_session() {
        let (mut t, s) = (CtrlTaps::default(), Instant::now());
        assert_eq!(taps(&mut t, s, &[0, 300, 600]), [false, false, true]);
        // And it starts over.
        assert_eq!(taps(&mut t, s, &[1000, 1300]), [false, false]);
    }

    #[test]
    fn slow_taps_dont() {
        let (mut t, s) = (CtrlTaps::default(), Instant::now());
        assert_eq!(taps(&mut t, s, &[0, 1100, 2200]), [false, false, false]);
        // The last two and one more, within 2 seconds of each other.
        assert_eq!(taps(&mut t, s, &[2600]), [true]);
    }

    #[test]
    fn shortcuts_and_held_ctrl_dont() {
        let (mut t, s) = (CtrlTaps::default(), Instant::now());
        for i in 0..3 {
            let a = i * 300;
            assert!(!t.key(true, true, ms(s, a)));
            assert!(!t.key(false, true, ms(s, a + 50)));
            assert!(!t.key(false, false, ms(s, a + 60)));
            assert!(!t.key(true, false, ms(s, a + 100)));
        }
        // Held for a second, with the key repeating.
        let mut t = CtrlTaps::default();
        assert_eq!(taps(&mut t, s, &[0, 300]), [false, false]);
        for r in (600..1600).step_by(30) {
            assert!(!t.key(true, true, ms(s, r)));
        }
        assert!(!t.key(true, false, ms(s, 1600)));
        assert_eq!(taps(&mut t, s, &[1800]), [false]);
    }

    #[test]
    fn typing_in_between_starts_over() {
        let (mut t, s) = (CtrlTaps::default(), Instant::now());
        assert_eq!(taps(&mut t, s, &[0, 300]), [false, false]);
        assert!(!t.key(false, true, ms(s, 500)));
        assert!(!t.key(false, false, ms(s, 550)));
        assert_eq!(taps(&mut t, s, &[700, 1000]), [false, false]);
        assert_eq!(taps(&mut t, s, &[1300]), [true]);
    }
}
