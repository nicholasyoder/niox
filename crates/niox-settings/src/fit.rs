//! Keeps the window as tall as its contents, until the user sizes it.
//!
//! Each frame, [`Fit::step`] gets the window's height and how much more
//! (or less) its contents need, and says what height to ask for, if any:
//! so the window opens at the right size and follows the contents as they
//! change (the peer form opening, a peer added). Once the window has a
//! height this didn't ask for (the user dragged it, or the compositor
//! tiled or maximized it), it's left alone.
//!
//! A request can be dropped without an answer (GNOME ignores one made
//! before it has configured the window), so one that leaves the window as
//! it was is made again, a few times, before giving up.

use std::time::{Duration, Instant};

/// The shortest height asked for.
pub const MIN_HEIGHT: f32 = 240.0;
/// Heights this close count as equal (rounding, scaling).
const SLACK: f32 = 2.0;
/// How long a resize may take before it's asked for again.
pub const RETRY: Duration = Duration::from_millis(250);
/// How many times a resize is asked for before giving up.
const TRIES: u32 = 5;

#[derive(Debug, Default)]
pub struct Fit {
    state: State,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum State {
    /// Not resized yet.
    #[default]
    Free,
    /// A resize was asked for and hasn't happened yet.
    Asked {
        height: f32,
        /// The height it was asked for from.
        from: f32,
        at: Instant,
        tries: u32,
    },
    /// The window is the height last asked for.
    Fitted(f32),
    /// The window has a height of someone else's choosing.
    Left,
}

impl Fit {
    /// The height to resize the window to, if any. `current` is its
    /// inner height now, `extra` how much more its contents need (`None`
    /// while they aren't ready), and `max` the tallest to ask for.
    pub fn step(
        &mut self,
        current: f32,
        extra: Option<f32>,
        max: f32,
        now: Instant,
    ) -> Option<f32> {
        match self.state {
            State::Left => return None,
            State::Asked { height, .. } if close(current, height) => {
                self.state = State::Fitted(height);
            }
            // Something else sized it meanwhile.
            State::Asked { from, .. } if !close(current, from) => {
                self.state = State::Left;
                return None;
            }
            State::Asked { at, .. } if now.duration_since(at) < RETRY => return None,
            State::Asked { tries, .. } if tries >= TRIES => {
                self.state = State::Left;
                return None;
            }
            // Unanswered: asked again below.
            State::Asked { .. } => {}
            State::Fitted(height) if !close(current, height) => {
                self.state = State::Left;
                return None;
            }
            State::Free | State::Fitted(_) => {}
        }
        let want = (current + extra?)
            .clamp(MIN_HEIGHT, max.max(MIN_HEIGHT))
            .round();
        if close(want, current) {
            self.state = State::Fitted(current);
            return None;
        }
        let tries = match self.state {
            State::Asked { tries, .. } => tries + 1,
            _ => 1,
        };
        self.state = State::Asked {
            height: want,
            from: current,
            at: now,
            tries,
        };
        Some(want)
    }

    /// Whether a resize is waiting for an answer, so the window should
    /// repaint after [`RETRY`] to check on it.
    pub fn waiting(&self) -> bool {
        matches!(self.state, State::Asked { .. })
    }
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() <= SLACK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn follows_the_contents_until_the_user_resizes() {
        let mut fit = Fit::default();
        let t = Instant::now();
        // Nothing to fit yet.
        assert_eq!(fit.step(600.0, None, 1000.0, t), None);
        // Shrinks to the contents, and waits for the resize.
        assert_eq!(fit.step(600.0, Some(-180.0), 1000.0, t), Some(420.0));
        assert_eq!(fit.step(600.0, Some(-180.0), 1000.0, t), None);
        assert_eq!(fit.step(420.0, Some(0.0), 1000.0, t), None);
        // Grows when the contents do, up to the most allowed.
        assert_eq!(fit.step(420.0, Some(200.0), 1000.0, t), Some(620.0));
        assert_eq!(fit.step(620.0, Some(900.0), 1000.0, t), Some(1000.0));
        assert_eq!(fit.step(1000.0, Some(520.0), 1000.0, t), None);
        // The user drags it: left alone from then on.
        assert_eq!(fit.step(700.0, Some(820.0), 1000.0, t), None);
        assert_eq!(fit.step(700.0, Some(-500.0), 1000.0, t), None);
    }

    #[test]
    fn an_unanswered_resize_is_asked_again_then_dropped() {
        let mut fit = Fit::default();
        let mut t = Instant::now();
        assert_eq!(fit.step(600.0, Some(-200.0), 1000.0, t), Some(400.0));
        assert!(fit.waiting());
        assert_eq!(fit.step(600.0, Some(-200.0), 1000.0, t), None);
        for _ in 1..TRIES {
            t += RETRY;
            assert_eq!(fit.step(600.0, Some(-200.0), 1000.0, t), Some(400.0));
        }
        t += RETRY;
        assert_eq!(fit.step(600.0, Some(-200.0), 1000.0, t), None);
        assert!(!fit.waiting());
        assert_eq!(fit.step(600.0, Some(-100.0), 1000.0, t), None);
    }

    #[test]
    fn a_retried_resize_that_lands_fits() {
        let mut fit = Fit::default();
        let t = Instant::now();
        assert_eq!(fit.step(560.0, Some(68.0), 1000.0, t), Some(628.0));
        assert_eq!(fit.step(560.0, Some(68.0), 1000.0, t + RETRY), Some(628.0));
        assert_eq!(fit.step(628.0, Some(0.0), 1000.0, t + RETRY), None);
        assert!(!fit.waiting());
        assert_eq!(fit.step(628.0, Some(150.0), 1000.0, t + RETRY), Some(778.0));
    }

    #[test]
    fn a_resize_by_someone_else_meanwhile_wins() {
        let mut fit = Fit::default();
        let t = Instant::now();
        assert_eq!(fit.step(600.0, Some(-200.0), 1000.0, t), Some(400.0));
        assert_eq!(fit.step(900.0, Some(-500.0), 1000.0, t + RETRY), None);
        assert_eq!(fit.step(900.0, Some(-500.0), 1000.0, t + RETRY * 2), None);
    }

    #[test]
    fn never_shorter_than_the_minimum() {
        let mut fit = Fit::default();
        let t = Instant::now();
        assert_eq!(fit.step(600.0, Some(-550.0), 1000.0, t), Some(MIN_HEIGHT));
    }
}
