//! Work / study / play session state machine (`Idle -> Working -> Finish/Cancel`).

use serde::{Deserialize, Serialize};

/// Activity category (`GraphHelper.Work.WorkType`). Work earns money, study and play earn experience.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkKind {
    Work,
    Study,
    Play,
}

impl WorkKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Work => "Work",
            Self::Study => "Study",
            Self::Play => "Play",
        }
    }
}

/// Balanced definition of one activity, taken from the content pack.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkSpec {
    pub name: String,
    pub graph: String,
    pub kind: WorkKind,
    pub time_mins: u32,
    /// Money (work) or experience (study, play) per unit of simulated time.
    pub money_base: f64,
    pub strength_food: f64,
    pub strength_drink: f64,
    pub feeling: f64,
    pub finish_bonus: f64,
}

impl WorkSpec {
    /// Reward for a full session of a well-fed, rested pet, such as `$184` or `1375 EXP`.
    #[must_use]
    pub fn best_reward_label(&self) -> String {
        // Four steps of 0.05 per minute at the highest efficiency of 1.7.
        let base = self.money_base * f64::from(self.time_mins) * 0.2 * 1.7;
        reward_label(self.kind, base * (1.0 + self.finish_bonus))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkSession {
    pub spec: WorkSpec,
    pub remaining_secs: f64,
    pub total_secs: f64,
    /// Money or experience collected so far, without the finish bonus.
    pub earned: f64,
    /// Part of the earnings the pet keeps: less than 1 when an agency takes a commission.
    #[serde(default = "full_share")]
    pub share: f64,
}

const fn full_share() -> f64 {
    1.0
}

impl WorkSession {
    #[must_use]
    pub fn new(spec: WorkSpec) -> Self {
        let total_secs = f64::from(spec.time_mins.max(1)) * 60.0;
        Self {
            spec,
            remaining_secs: total_secs,
            total_secs,
            earned: 0.0,
            share: 1.0,
        }
    }

    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.remaining_secs <= 1e-6
    }

    #[must_use]
    pub fn progress_ratio(&self) -> f64 {
        if self.total_secs <= 0.0 {
            1.0
        } else {
            ((self.total_secs - self.remaining_secs) / self.total_secs).clamp(0.0, 1.0)
        }
    }

    /// Human-readable reward such as `$42` or `120 EXP`.
    #[must_use]
    pub fn earned_label(&self) -> String {
        reward_label(self.spec.kind, self.earned)
    }

    pub(crate) fn report(self, end: WorkEnd) -> WorkReport {
        WorkReport {
            minutes: ((self.total_secs - self.remaining_secs) / 60.0).round() as u32,
            name: self.spec.name,
            kind: self.spec.kind,
            earned: self.earned,
            end,
        }
    }
}

fn reward_label(kind: WorkKind, amount: f64) -> String {
    match kind {
        WorkKind::Work => format!("${amount:.0}"),
        WorkKind::Study | WorkKind::Play => format!("{amount:.0} EXP"),
    }
}

/// Why an activity ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkEnd {
    Completed,
    /// The pet became too ill to go on (`FinishWorkInfo.StopReason.StateFail`).
    TooIll,
    Canceled,
}

/// Summary of an ended activity, including the finish bonus when it was completed.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkReport {
    pub name: String,
    pub kind: WorkKind,
    pub earned: f64,
    pub minutes: u32,
    pub end: WorkEnd,
}

impl WorkReport {
    /// Speech bubble text for this result.
    #[must_use]
    pub fn message(&self) -> String {
        let reward = reward_label(self.kind, self.earned);
        let Self { name, minutes, .. } = self;
        match self.end {
            WorkEnd::Completed => format!("{name} done! Earned {reward} in {minutes} min."),
            WorkEnd::TooIll => format!("I feel too sick for {name}... I got {reward} so far."),
            WorkEnd::Canceled => format!("Stopped {name}. Earned {reward} in {minutes} min."),
        }
    }
}
