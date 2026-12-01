//! Touch strip gestures.
//!
//! While a finger is on the strip the device repeats code `0x00` about every
//! 35 ms (its state byte is a rough finger position). When the finger lifts it
//! sends one final code: `0x40`-`0x43` for a tap on dial 1-4, `0x38`/`0x39`
//! for a swipe, or nothing more when it didn't recognise the touch (the ends
//! of the strip, the line between two dials). Measured on a VSDInside N4 Pro,
//! firmware 02.010 (issue #15).
//!
//! Some devices send only `0x00` for a tap on position 1. On those, a touch
//! that goes quiet without a final code counts as a tap on dial 1
//! (`Kind::strip_silent_touch_is_dial_1`).
//!
//! `process_input` is a plain function pointer, so the open touch lives in a
//! static: one touch strip at a time.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long after the last `0x00` a touch counts as over. Frames repeat every
/// ~35 ms and the final code follows the last frame by at most ~35 ms.
pub const LIFT_TIMEOUT: Duration = Duration::from_millis(100);

#[derive(Debug, Default)]
pub struct Touch {
    /// When the last `0x00` frame of the open touch arrived.
    last_frame: Option<Instant>,
}

impl Touch {
    pub const fn new() -> Self {
        Self { last_frame: None }
    }

    /// A `0x00` frame: a finger is on the strip.
    pub fn frame(&mut self, now: Instant) {
        self.last_frame = Some(now);
    }

    /// A final code (tap or swipe) closed the touch.
    pub fn finish(&mut self) {
        self.last_frame = None;
    }

    /// How long to wait for more input before the open touch expires, or
    /// `None` when no touch is open.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let last = self.last_frame?;
        Some(LIFT_TIMEOUT.saturating_sub(now.saturating_duration_since(last)))
    }

    /// Closes the open touch if it went quiet without a final code. True when
    /// it did: the touch ended with no tap or swipe.
    pub fn expire(&mut self, now: Instant) -> bool {
        match self.last_frame {
            Some(last) if now.saturating_duration_since(last) >= LIFT_TIMEOUT => {
                self.last_frame = None;
                true
            }
            _ => false,
        }
    }
}

pub static TOUCH: Mutex<Touch> = Mutex::new(Touch::new());

pub fn touch() -> std::sync::MutexGuard<'static, Touch> {
    TOUCH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn tap_with_a_final_code_never_expires() {
        let start = Instant::now();
        let mut touch = Touch::new();
        touch.frame(start);
        assert_eq!(touch.wait(start + ms(30)), Some(ms(70)));
        touch.finish();
        assert_eq!(touch.wait(start + ms(200)), None);
        assert!(!touch.expire(start + ms(200)));
    }

    #[test]
    fn hold_stays_open_while_frames_repeat() {
        let start = Instant::now();
        let mut touch = Touch::new();
        for i in 0..60 {
            touch.frame(start + ms(35 * i));
            assert!(!touch.expire(start + ms(35 * i + 34)));
        }
    }

    #[test]
    fn touch_without_a_final_code_expires_once() {
        let start = Instant::now();
        let mut touch = Touch::new();
        touch.frame(start);
        touch.frame(start + ms(35));
        assert!(!touch.expire(start + ms(100)));
        assert!(touch.expire(start + ms(135)));
        assert!(!touch.expire(start + ms(300)));
    }
}
