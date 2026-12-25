//! Timed food buffs and activity-dependent attribute modifiers (`VPet_Simulator.Windows.Interface.Buff`).

use serde::{Deserialize, Serialize};

const MAX_MULTIPLIER: f64 = 20.0;

/// Activity bits used by buff masks (`PetActivity`).
pub mod activity {
    pub const IDLE: u32 = 1;
    pub const SLEEP: u32 = 1 << 1;
    pub const STUDY: u32 = 1 << 2;
    pub const WORK: u32 = 1 << 3;
    pub const PLAY: u32 = 1 << 4;
    pub const TAKE_ITEM: u32 = 1 << 7;
    pub const ALL: u32 = 255;
}

/// Multipliers of one buff; `1.0` leaves an attribute unchanged. The `*_max` values are added
/// to the attribute caps as a fraction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BuffEffect {
    pub activity: u32,
    pub debuff: bool,
    pub strength: f64,
    pub food: f64,
    pub drink: f64,
    pub feeling: f64,
    pub health: f64,
    pub money: f64,
    pub experience: f64,
    pub likability: f64,
    pub strength_cost: f64,
    pub food_cost: f64,
    pub drink_cost: f64,
    pub feeling_cost: f64,
    pub health_cost: f64,
    pub strength_max: f64,
    pub feeling_max: f64,
}

impl Default for BuffEffect {
    fn default() -> Self {
        Self {
            activity: activity::ALL,
            debuff: false,
            strength: 1.0,
            food: 1.0,
            drink: 1.0,
            feeling: 1.0,
            health: 1.0,
            money: 1.0,
            experience: 1.0,
            likability: 1.0,
            strength_cost: 1.0,
            food_cost: 1.0,
            drink_cost: 1.0,
            feeling_cost: 1.0,
            health_cost: 1.0,
            strength_max: 0.0,
            feeling_max: 0.0,
        }
    }
}

impl BuffEffect {
    /// Combine every buff that is active during `current` (an [`activity`] bit): gains add up,
    /// costs multiply, and the result is capped only once all buffs are included.
    #[must_use]
    pub fn combined<'a>(buffs: impl Iterator<Item = &'a Self>, current: u32) -> Self {
        let mut sum = Self::default();
        for b in buffs.filter(|b| b.activity & current != 0) {
            sum.strength += b.strength - 1.0;
            sum.food += b.food - 1.0;
            sum.drink += b.drink - 1.0;
            sum.feeling += b.feeling - 1.0;
            sum.health += b.health - 1.0;
            sum.money += b.money - 1.0;
            sum.experience += b.experience - 1.0;
            sum.likability += b.likability - 1.0;
            sum.strength_cost *= b.strength_cost;
            sum.food_cost *= b.food_cost;
            sum.drink_cost *= b.drink_cost;
            sum.feeling_cost *= b.feeling_cost;
            sum.health_cost *= b.health_cost;
            sum.strength_max += b.strength_max;
            sum.feeling_max += b.feeling_max;
        }
        for v in [
            &mut sum.strength,
            &mut sum.food,
            &mut sum.drink,
            &mut sum.feeling,
            &mut sum.health,
            &mut sum.money,
            &mut sum.experience,
            &mut sum.likability,
            &mut sum.strength_cost,
            &mut sum.food_cost,
            &mut sum.drink_cost,
            &mut sum.feeling_cost,
            &mut sum.health_cost,
        ] {
            *v = v.clamp(0.0, MAX_MULTIPLIER);
        }
        for v in [&mut sum.strength_max, &mut sum.feeling_max] {
            *v = (1.0 + *v).clamp(0.5, MAX_MULTIPLIER) - 1.0;
        }
        sum
    }
}

/// A named buff as granted by a food item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuffGrant {
    pub id: String,
    pub name: String,
    pub effect: BuffEffect,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuffState {
    pub id: String,
    pub source_item: String,
    pub ends_at_unix: i64,
    /// Display name; empty in saves written before buffs were loaded from the content pack.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub effect: BuffEffect,
}

impl BuffState {
    #[must_use]
    pub fn from_grant(
        grant: &BuffGrant,
        source_item: &str,
        now_unix: i64,
        duration_mins: u32,
    ) -> Self {
        Self {
            id: grant.id.clone(),
            source_item: source_item.to_owned(),
            ends_at_unix: now_unix.saturating_add(i64::from(duration_mins) * 60),
            name: grant.name.clone(),
            effect: grant.effect.clone(),
        }
    }

    #[must_use]
    pub const fn is_expired(&self, now_unix: i64) -> bool {
        now_unix >= self.ends_at_unix
    }
}
