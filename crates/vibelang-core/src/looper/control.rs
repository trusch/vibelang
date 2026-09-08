//! Footswitch/button gesture decoding for looper control bindings.
//!
//! MIDI gives us levels (CC value, note on/off). Loopers want gestures:
//! a press, a quick double-press, and a long hold. The decoder is pure and
//! clock-injected so the state machine tests can drive it deterministically.

use std::time::{Duration, Instant};

/// Two presses closer than this are a double-press.
pub const DOUBLE_PRESS_WINDOW: Duration = Duration::from_millis(350);
/// Holding a button this long fires a hold gesture (used for clear).
pub const HOLD_DURATION: Duration = Duration::from_millis(1000);
/// CC values at or above this count as "pressed" (sustain-pedal convention).
pub const CC_PRESS_THRESHOLD: u8 = 64;

/// A decoded control gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gesture {
    /// Button went down. Always emitted first, even when a double-press or
    /// hold follows — the state machine reverts the press effect if needed.
    Press,
    /// Second press inside [`DOUBLE_PRESS_WINDOW`].
    DoublePress,
    /// Button held for [`HOLD_DURATION`].
    Hold,
}

/// Edge/timing decoder for one binding.
#[derive(Debug, Clone, Default)]
pub struct ButtonDecoder {
    /// Latching switches report a press on every level change.
    latching: bool,
    level: bool,
    last_press_at: Option<Instant>,
    pressed_since: Option<Instant>,
    hold_fired: bool,
}

impl ButtonDecoder {
    pub fn new(latching: bool) -> Self {
        Self {
            latching,
            ..Self::default()
        }
    }

    /// Feed a new physical level. Returns the gestures it produced.
    pub fn on_level(&mut self, high: bool, now: Instant) -> Vec<Gesture> {
        let mut gestures = Vec::new();
        if high == self.level {
            return gestures;
        }
        self.level = high;

        let is_press = high || self.latching;
        if is_press {
            gestures.push(Gesture::Press);
            if let Some(last) = self.last_press_at {
                if now.saturating_duration_since(last) <= DOUBLE_PRESS_WINDOW {
                    gestures.push(Gesture::DoublePress);
                    // A double-press consumes both presses.
                    self.last_press_at = None;
                } else {
                    self.last_press_at = Some(now);
                }
            } else {
                self.last_press_at = Some(now);
            }
            self.pressed_since = if self.latching { None } else { Some(now) };
            self.hold_fired = false;
        } else {
            if let Some(since) = self.pressed_since.take() {
                if !self.hold_fired && now.saturating_duration_since(since) >= HOLD_DURATION {
                    gestures.push(Gesture::Hold);
                }
            }
            self.hold_fired = false;
        }
        gestures
    }

    /// Periodic poll: fires [`Gesture::Hold`] once while the button stays down.
    pub fn tick(&mut self, now: Instant) -> Option<Gesture> {
        let since = self.pressed_since?;
        if self.hold_fired || now.saturating_duration_since(since) < HOLD_DURATION {
            return None;
        }
        self.hold_fired = true;
        Some(Gesture::Hold)
    }

    pub fn is_pressed(&self) -> bool {
        self.level
    }
}

/// Map a CC value to a button level.
pub fn cc_is_pressed(value: u8) -> bool {
    value >= CC_PRESS_THRESHOLD
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(ms: u64) -> Instant {
        // A fixed epoch far enough in the past for saturating math.
        static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        *EPOCH.get_or_init(Instant::now) + Duration::from_millis(ms)
    }

    #[test]
    fn press_release_yields_single_press() {
        let mut d = ButtonDecoder::new(false);
        assert_eq!(d.on_level(true, t(0)), vec![Gesture::Press]);
        assert!(d.on_level(false, t(100)).is_empty());
        assert!(
            d.on_level(false, t(120)).is_empty(),
            "repeated level is ignored"
        );
    }

    #[test]
    fn two_quick_presses_yield_double_press() {
        let mut d = ButtonDecoder::new(false);
        assert_eq!(d.on_level(true, t(0)), vec![Gesture::Press]);
        d.on_level(false, t(50));
        assert_eq!(
            d.on_level(true, t(200)),
            vec![Gesture::Press, Gesture::DoublePress]
        );
        d.on_level(false, t(250));
        // A third press restarts the window instead of chaining doubles.
        assert_eq!(d.on_level(true, t(400)), vec![Gesture::Press]);
    }

    #[test]
    fn slow_presses_stay_single() {
        let mut d = ButtonDecoder::new(false);
        d.on_level(true, t(0));
        d.on_level(false, t(50));
        assert_eq!(d.on_level(true, t(1000)), vec![Gesture::Press]);
    }

    #[test]
    fn hold_fires_once_from_tick_then_not_on_release() {
        let mut d = ButtonDecoder::new(false);
        d.on_level(true, t(0));
        assert_eq!(d.tick(t(500)), None);
        assert_eq!(d.tick(t(1000)), Some(Gesture::Hold));
        assert_eq!(d.tick(t(1500)), None);
        assert!(d.on_level(false, t(1600)).is_empty());
    }

    #[test]
    fn hold_fires_on_release_when_no_tick_saw_it() {
        let mut d = ButtonDecoder::new(false);
        d.on_level(true, t(0));
        assert_eq!(d.on_level(false, t(1200)), vec![Gesture::Hold]);
    }

    #[test]
    fn latching_switch_treats_every_change_as_press() {
        let mut d = ButtonDecoder::new(true);
        assert_eq!(d.on_level(true, t(0)), vec![Gesture::Press]);
        assert_eq!(d.on_level(false, t(2000)), vec![Gesture::Press]);
        assert_eq!(d.tick(t(5000)), None, "latching switches never hold");
    }

    #[test]
    fn cc_threshold_matches_sustain_pedal_convention() {
        assert!(!cc_is_pressed(0));
        assert!(!cc_is_pressed(63));
        assert!(cc_is_pressed(64));
        assert!(cc_is_pressed(127));
    }
}
