//! The work schedule and its agency packages (`ScheduleTask` of the original).

use serde::{Deserialize, Serialize};

use crate::work::WorkKind;

/// Seconds of break after each finished activity.
pub const BREAK_SECS: f64 = 30.0;
/// Entries a schedule may hold.
pub const MAX_ENTRIES: usize = 16;

/// A package as offered by the content pack (`SchedulePackage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PackageOffer {
    pub name: String,
    pub kind: WorkKind,
    /// Share of the earnings the agency keeps.
    pub commission: f64,
    pub level_in_need: f64,
    pub days: u32,
    pub price: f64,
}

impl PackageOffer {
    /// What a pet of `level` pays.
    #[must_use]
    pub fn price_for(&self, level: u32) -> f64 {
        self.price * (200.0 * f64::from(level.max(1)) - 100.0)
    }

    /// The highest activity level the package then covers.
    #[must_use]
    pub fn covers(&self, level: u32) -> u32 {
        (f64::from(level.max(1)) / self.level_in_need.max(1.0)) as u32
    }
}

/// A signed package.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    pub offer: PackageOffer,
    pub signed_level: u32,
    pub paid: f64,
    pub ends_at_unix: i64,
    pub auto_renew: bool,
}

impl Package {
    #[must_use]
    pub const fn is_active(&self, now_unix: i64) -> bool {
        now_unix < self.ends_at_unix
    }

    /// Money returned for the unused time when another package replaces this one.
    #[must_use]
    pub fn refund(&self, now_unix: i64) -> f64 {
        let total = f64::from(self.offer.days.max(1)) * 86_400.0;
        self.paid * ((self.ends_at_unix - now_unix).max(0) as f64 / total).min(1.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Entry {
    Activity(String),
    Break { mins: u32 },
}

impl Entry {
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Self::Activity(name) => name.clone(),
            Self::Break { mins } => format!("Break, {mins} min"),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Schedule {
    pub entries: Vec<Entry>,
    pub next: usize,
    pub running: bool,
    /// Seconds of break left before the next entry.
    pub rest_secs: f64,
    pub work_package: Option<Package>,
    pub study_package: Option<Package>,
}

impl Schedule {
    #[must_use]
    pub const fn package(&self, kind: WorkKind) -> Option<&Package> {
        match kind {
            WorkKind::Work => self.work_package.as_ref(),
            WorkKind::Study => self.study_package.as_ref(),
            WorkKind::Play => None,
        }
    }

    pub fn package_mut(&mut self, kind: WorkKind) -> Option<&mut Option<Package>> {
        match kind {
            WorkKind::Work => Some(&mut self.work_package),
            WorkKind::Study => Some(&mut self.study_package),
            WorkKind::Play => None,
        }
    }

    pub fn add(&mut self, entry: Entry) -> bool {
        let room = self.entries.len() < MAX_ENTRIES;
        if room {
            self.entries.push(entry);
        }
        room
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.next = 0;
        self.stop();
    }

    pub const fn stop(&mut self) {
        self.running = false;
        self.rest_secs = 0.0;
    }
}
