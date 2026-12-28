//! Daily gift, getting tired of a food, trips and the focus timer.

use serde::{Deserialize, Serialize};

/// Foods in a daily gift.
pub const GIFT_SIZE: usize = 3;
pub const FOCUS_MINS: u32 = 25;
pub const BREAK_MINS: u32 = 5;
pub const FOCUS_ROUNDS: u32 = 4;

/// What the player switched on; all of it can be turned off to keep the original feel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub liveliness: crate::behaviour::Liveliness,
    pub naps: bool,
    pub follow_clock: bool,
    pub notice_away: bool,
    pub daily_gift: bool,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            liveliness: crate::behaviour::Liveliness::Calm,
            naps: true,
            follow_clock: true,
            notice_away: true,
            daily_gift: true,
        }
    }
}

/// How much of a food's benefit is left when it is still `hours` from being fresh again
/// (`Food.GetEatRates`): body stats fade gently, mood, affection and experience quickly.
#[must_use]
pub fn eat_rates(hours: f64, step: f64) -> (f64, f64) {
    if hours <= 0.0 {
        return (1.0, 1.0);
    }
    (
        (1.0 - hours * 0.1).max(0.5),
        0.75_f64.powf(hours / step).max(0.1),
    )
}

/// A place the pet can travel to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Destination {
    pub name: &'static str,
    pub mins: u32,
    pub cost: f64,
    pub feeling: f64,
    pub exp: f64,
    pub souvenirs: usize,
}

pub const DESTINATIONS: [Destination; 3] = [
    Destination {
        name: "Park",
        mins: 15,
        cost: 30.0,
        feeling: 20.0,
        exp: 20.0,
        souvenirs: 1,
    },
    Destination {
        name: "Beach",
        mins: 60,
        cost: 120.0,
        feeling: 40.0,
        exp: 100.0,
        souvenirs: 2,
    },
    Destination {
        name: "Mountain",
        mins: 240,
        cost: 400.0,
        feeling: 80.0,
        exp: 450.0,
        souvenirs: 4,
    },
];

#[must_use]
pub fn destination(name: &str) -> Option<&'static Destination> {
    DESTINATIONS
        .iter()
        .find(|d| d.name.eq_ignore_ascii_case(name))
}

/// A trip under way; it goes on while the app is closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trip {
    pub place: String,
    pub ends_at_unix: i64,
}

impl Trip {
    #[must_use]
    pub fn mins_left(&self, now_unix: i64) -> i64 {
        ((self.ends_at_unix - now_unix).max(0) + 59) / 60
    }
}

/// What the pet brought home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TripReport {
    pub place: String,
    pub souvenirs: Vec<String>,
}

/// A Pomodoro round: focus, then a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Focus {
    pub resting: bool,
    pub ends_at_unix: i64,
    pub round: u32,
}

impl Focus {
    #[must_use]
    pub const fn start(now_unix: i64) -> Self {
        Self {
            resting: false,
            ends_at_unix: now_unix + FOCUS_MINS as i64 * 60,
            round: 1,
        }
    }

    #[must_use]
    pub fn mins_left(&self, now_unix: i64) -> i64 {
        ((self.ends_at_unix - now_unix).max(0) + 59) / 60
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusEvent {
    Break,
    Focus,
    Done,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_food_eaten_again_and_again_helps_less() {
        assert_eq!(eat_rates(0.0, 1.5), (1.0, 1.0));
        let (body, mood) = eat_rates(1.5, 1.5);
        assert!((body - 0.85).abs() < 1e-9 && (mood - 0.75).abs() < 1e-9);
        assert_eq!(eat_rates(100.0, 1.5), (0.5, 0.1));
    }
}
