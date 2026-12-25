//! Deterministic 10 Hz `World` simulation loop with injected timestamps.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    ModeType,
    buff::{BuffEffect, BuffState, activity},
    item::{FoodEffect, Inventory},
    rng::DeterministicRng,
    schedule::ScheduledTask,
    stats::{PetState, Statistics},
    work::{WorkEnd, WorkKind, WorkReport, WorkSession},
};

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ActionError {
    #[error("insufficient money and item not in inventory")]
    InsufficientFunds,
    #[error("pet level {current} is below required level {required}")]
    LevelTooLow { current: u32, required: u32 },
    #[error("too sick to work, needs medicine and rest first")]
    TooIll,
}

/// Simulated seconds between two [`World::logic_step`] calls (`Setting.LogicInterval`).
const LOGIC_PERIOD_SECS: f64 = 15.0;
/// Simulated time credited per logic step (`Main.FunctionSpend(0.05)`).
const TIME_PASS: f64 = 0.05;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct World {
    pub profile: String,
    pub pet: PetState,
    pub inventory: Inventory,
    pub buffs: Vec<BuffState>,
    pub active_work: Option<WorkSession>,
    pub schedule: Vec<ScheduledTask>,
    pub statistics: Statistics,
    pub rng: DeterministicRng,
    pub output_positions: BTreeMap<String, (i32, i32)>,
    logic_acc_secs: f64,
    /// Simulated seconds since the owner last interacted; mood drops once it exceeds a minute.
    since_interaction_secs: f64,
}

impl Default for World {
    fn default() -> Self {
        Self::new("default", "Loris", 0x5650_4554_5255_5354)
    }
}

impl World {
    #[must_use]
    pub fn new(profile: impl Into<String>, pet_name: impl Into<String>, seed: u64) -> Self {
        Self {
            profile: profile.into(),
            pet: PetState::new(pet_name),
            inventory: Inventory::default(),
            buffs: Vec::new(),
            active_work: None,
            schedule: Vec::new(),
            statistics: Statistics::default(),
            rng: DeterministicRng::from_seed(seed),
            output_positions: BTreeMap::new(),
            logic_acc_secs: 0.0,
            since_interaction_secs: 0.0,
        }
    }

    /// Combined buff modifiers for the given [`activity`] bit.
    #[must_use]
    pub fn modifiers(&self, current: u32) -> BuffEffect {
        BuffEffect::combined(self.buffs.iter().map(|b| &b.effect), current)
    }

    const fn current_activity(&self) -> u32 {
        match &self.active_work {
            Some(w) => match w.spec.kind {
                WorkKind::Work => activity::WORK,
                WorkKind::Study => activity::STUDY,
                WorkKind::Play => activity::PLAY,
            },
            None if self.pet.sleeping => activity::SLEEP,
            None => activity::IDLE,
        }
    }

    /// Drop expired buffs and derive the attribute caps from the remaining ones.
    fn refresh_buffs(&mut self, now_unix: i64) {
        self.buffs.retain(|b| !b.is_expired(now_unix));
        let m = self.modifiers(self.current_activity());
        self.pet.attr_limit_strength = m.strength_max;
        self.pet.attr_limit_feeling = m.feeling_max;
    }

    /// Record that the owner paid attention to the pet, which keeps its mood from dropping.
    pub const fn note_interaction(&mut self) {
        self.since_interaction_secs = 0.0;
    }

    /// Feed `food` from inventory if owned, otherwise purchase with `pet.money`.
    pub fn feed(&mut self, food: &FoodEffect, now_unix: i64) -> Result<u32, ActionError> {
        if !self.inventory.consume(&food.name, 1) {
            if food.price > 0.0 && self.pet.money < food.price {
                return Err(ActionError::InsufficientFunds);
            }
            self.pet.money = (self.pet.money - food.price.max(0.0)).max(0.0);
        }

        self.note_interaction();
        // A new buff already counts for the food that grants it.
        if food.buff_time_mins > 0 {
            for grant in &food.buffs {
                self.buffs.retain(|b| b.id != grant.id);
                self.buffs.push(BuffState::from_grant(
                    grant,
                    &food.name,
                    now_unix,
                    food.buff_time_mins,
                ));
            }
        }
        self.refresh_buffs(now_unix);
        let m = self.modifiers(activity::TAKE_ITEM);
        // Buffs only strengthen benefits; side effects keep their full size.
        let gain = |value: f64, factor: f64| if value > 0.0 { value * factor } else { value };

        let gained_levels = self.pet.add_exp(gain(food.exp, m.experience));
        let half_s = gain(food.strength, m.strength) * 0.5;
        self.pet.add_strength(half_s);
        self.pet.store_strength += half_s;

        let half_f = gain(food.strength_food, m.food) * 0.5;
        self.pet.add_food(half_f);
        self.pet.store_strength_food += half_f;

        let half_d = gain(food.strength_drink, m.drink) * 0.5;
        self.pet.add_drink(half_d);
        self.pet.store_strength_drink += half_d;

        self.pet.add_feeling(gain(food.feeling, m.feeling));
        self.pet.add_health(gain(food.health, m.health));
        self.pet.add_likability(gain(food.likability, m.likability));

        self.pet.mode = self.pet.cal_mode();
        self.statistics.times_fed += 1;
        Ok(gained_levels)
    }

    /// Head pat, body touch, or cheek pinch (`Main.ApplyTouchAttributes`): trades a little
    /// stamina for mood. Returns whether the touch had an effect.
    pub fn touch(&mut self) -> bool {
        self.note_interaction();
        self.statistics.times_petted += 1;
        if self.pet.strength < 10.0 || self.pet.feeling >= self.pet.feeling_max() {
            return false;
        }
        let m = self.modifiers(self.current_activity());
        self.pet.add_strength(-2.0 * m.strength_cost);
        self.pet.add_feeling(m.feeling);
        self.pet.mode = self.pet.cal_mode();
        true
    }

    pub fn set_sleeping(&mut self, sleeping: bool) {
        self.note_interaction();
        self.pet.sleeping = sleeping;
        if sleeping {
            self.active_work = None;
        }
    }

    pub fn start_work(
        &mut self,
        session: WorkSession,
        required_level: u32,
    ) -> Result<(), ActionError> {
        if self.pet.level < required_level {
            return Err(ActionError::LevelTooLow {
                current: self.pet.level,
                required: required_level,
            });
        }
        if self.pet.mode == ModeType::Ill {
            return Err(ActionError::TooIll);
        }
        self.note_interaction();
        self.pet.sleeping = false;
        self.active_work = Some(session);
        Ok(())
    }

    /// Stop the current activity early. What was earned so far is kept, without the bonus.
    pub fn cancel_work(&mut self) -> Option<WorkReport> {
        self.active_work.take().map(|w| w.report(WorkEnd::Canceled))
    }

    /// Advance the world deterministically by `dt_secs` (standard: `0.1` s at 10 Hz).
    /// Returns a report if the active work session ended during this tick.
    pub fn tick(&mut self, dt_secs: f64, now_unix: i64) -> Option<WorkReport> {
        let dt = dt_secs.clamp(0.0, 60.0);
        self.statistics.ticks_simulated += 1;
        self.since_interaction_secs += dt;
        self.refresh_buffs(now_unix);
        if let Some(work) = &mut self.active_work {
            work.remaining_secs = (work.remaining_secs - dt).max(0.0);
        }

        // Stats change every 15 simulated seconds, whatever the tick rate. The epsilon absorbs
        // rounding so that 150 ticks of 0.1 s make exactly one step.
        self.logic_acc_secs += dt;
        while self.logic_acc_secs + 1e-6 >= LOGIC_PERIOD_SECS {
            self.logic_acc_secs = (self.logic_acc_secs - LOGIC_PERIOD_SECS).max(0.0);
            self.logic_step();
        }
        self.pet.mode = self.pet.cal_mode();

        let mut work = self.active_work.take()?;
        if work.is_finished() {
            let bonus = work.earned * work.spec.finish_bonus;
            self.pay(work.spec.kind, bonus);
            work.earned += bonus;
            self.statistics.works_completed += 1;
            return Some(work.report(WorkEnd::Completed));
        }
        if self.pet.mode == ModeType::Ill {
            return Some(work.report(WorkEnd::TooIll));
        }
        self.active_work = Some(work);
        None
    }

    fn pay(&mut self, kind: WorkKind, amount: f64) {
        match kind {
            WorkKind::Work => self.pet.money += amount,
            WorkKind::Study | WorkKind::Play => {
                let _ = self.pet.add_exp(amount);
            }
        }
    }

    /// 1 or 2, like upstream `Function.Rnd.Next(1, 3)`.
    fn roll_health_bonus(&mut self) -> f64 {
        if self.rng.next_u64() & 1 == 0 {
            1.0
        } else {
            2.0
        }
    }

    /// One metabolism step (`Main.FunctionSpend`).
    fn logic_step(&mut self) {
        let m = self.modifiers(self.current_activity());
        self.pet.store_take();

        let idle_mins = self.since_interaction_secs / 60.0;
        let mood_drop = if idle_mins < 1.0 {
            0.0
        } else {
            (idle_mins.sqrt() * TIME_PASS / 4.0).min(self.pet.feeling_max() / 800.0)
        };
        let max = self.pet.strength_max();
        let (sm25, sm50, sm60, sm75) = (max * 0.25, max * 0.5, max * 0.6, max * 0.75);

        if let Some(mut work) = self.active_work.take() {
            self.work_step(&mut work, &m, mood_drop, sm25, sm60);
            self.active_work = Some(work);
        } else if self.pet.sleeping {
            // Sleeping slowly restores everything except mood, which stays as it is.
            self.pet.add_strength(TIME_PASS * 2.0 * m.strength);
            self.pet.add_food(TIME_PASS * m.food);
            if self.pet.strength_food <= sm25 {
                self.pet.add_food(TIME_PASS * m.food);
            } else if self.pet.strength_food >= sm75 {
                self.pet.add_health(TIME_PASS * 2.0 * m.health);
            }
            self.pet.add_drink(TIME_PASS * m.drink);
            if self.pet.strength_drink >= sm25 {
                self.pet.add_drink(TIME_PASS * m.drink);
            }
            self.note_interaction();
        } else {
            let mut add_health = -2.0;
            if self.pet.strength_food >= sm50 {
                self.pet
                    .spend_needs(TIME_PASS * m.food_cost, 0.0, 0.0, m.health_cost);
                self.pet.add_strength(TIME_PASS * m.strength);
                if self.pet.strength_food >= sm75 {
                    add_health += self.roll_health_bonus();
                }
            } else if self.pet.strength_food <= sm25 {
                let loss = self.rng.next_f64_unit() * TIME_PASS * m.health_cost;
                self.pet.add_health(-loss);
                add_health -= 2.0;
            }
            if self.pet.strength_drink >= sm50 {
                self.pet
                    .spend_needs(0.0, TIME_PASS * m.drink_cost, 0.0, m.health_cost);
                self.pet.add_strength(TIME_PASS * m.strength);
                if self.pet.strength_drink >= sm75 {
                    add_health += self.roll_health_bonus();
                }
            } else if self.pet.strength_drink <= sm25 {
                let loss = self.rng.next_f64_unit() * TIME_PASS * m.health_cost;
                self.pet.add_health(-loss);
                add_health -= 2.0;
            }
            if add_health > 0.0 {
                self.pet.add_health(add_health * TIME_PASS * m.health);
            }
            self.pet.spend_needs(
                TIME_PASS * m.food_cost,
                TIME_PASS * m.drink_cost,
                mood_drop * m.feeling_cost,
                m.health_cost,
            );
        }

        // A good mood builds affection and health; a bad one costs affection.
        let _ = self.pet.add_exp(TIME_PASS * m.experience);
        let feeling_max = self.pet.feeling_max();
        if self.pet.feeling >= feeling_max * 0.75 {
            if self.pet.feeling >= feeling_max * 0.90 {
                self.pet.add_likability(TIME_PASS * m.likability);
            }
            let _ = self.pet.add_exp(TIME_PASS * 2.0 * m.experience);
            self.pet.add_health(TIME_PASS * m.health);
        } else if self.pet.feeling <= 25.0 {
            self.pet.add_likability(-TIME_PASS);
            let _ = self.pet.add_exp(-TIME_PASS);
        }
        if self.pet.strength_drink <= sm25 {
            let _ = self.pet.add_exp(-TIME_PASS);
        }
    }

    /// The better fed and rested the pet is, the more it earns per step (`0.3x` to `1.7x`).
    fn work_step(
        &mut self,
        work: &mut WorkSession,
        m: &BuffEffect,
        mood_drop: f64,
        sm25: f64,
        sm60: f64,
    ) {
        let spec = &work.spec;
        let mut need_food = TIME_PASS * spec.strength_food;
        let mut need_drink = TIME_PASS * spec.strength_drink;
        let mut efficiency = 0.0;
        let mut add_health = -2.0;

        // Spare stamina covers part of the hunger and thirst.
        let (stamina_food, stamina_drink) = (need_food * 0.3, need_drink * 0.3);
        if self.pet.strength > sm25 + stamina_food + stamina_drink {
            self.pet
                .add_strength(-(stamina_food + stamina_drink) * m.strength_cost);
            efficiency += 0.1;
            need_food -= stamina_food;
            need_drink -= stamina_drink;
        }

        if self.pet.strength_food <= sm25 {
            self.pet
                .spend_needs(need_food / 2.0 * m.food_cost, 0.0, 0.0, m.health_cost);
            efficiency += 0.2;
            if self.pet.strength >= need_food {
                self.pet.add_strength(-need_food * m.strength_cost);
                efficiency += 0.1;
            }
            add_health -= 2.0;
        } else {
            self.pet
                .spend_needs(need_food * m.food_cost, 0.0, 0.0, m.health_cost);
            efficiency += 0.4;
            if self.pet.strength_food >= sm60 {
                add_health += self.roll_health_bonus();
                efficiency += 0.1;
            }
        }
        if self.pet.strength_drink <= sm25 {
            self.pet
                .spend_needs(0.0, need_drink / 2.0 * m.drink_cost, 0.0, m.health_cost);
            efficiency += 0.2;
            if self.pet.strength >= need_drink {
                self.pet.add_strength(-need_drink * m.strength_cost);
                efficiency += 0.1;
            }
            add_health -= 2.0;
        } else {
            self.pet
                .spend_needs(0.0, need_drink * m.drink_cost, 0.0, m.health_cost);
            efficiency += 0.4;
            if self.pet.strength_drink >= sm60 {
                add_health += self.roll_health_bonus();
                efficiency += 0.1;
            }
        }
        if add_health > 0.0 {
            self.pet.add_health(add_health * TIME_PASS * m.health);
        }

        let factor = match spec.kind {
            WorkKind::Work => m.money,
            WorkKind::Study | WorkKind::Play => m.experience,
        };
        let earned = (TIME_PASS * spec.money_base * (2.0 * efficiency - 0.5)).max(0.0) * factor;
        let feeling = if spec.kind == WorkKind::Play {
            self.note_interaction();
            let factor = if spec.feeling > 0.0 {
                m.feeling_cost
            } else {
                m.feeling
            };
            spec.feeling * TIME_PASS * factor
        } else {
            mood_drop * (0.5 + spec.feeling / 2.0) * m.feeling_cost
        };
        self.pay(work.spec.kind, earned);
        work.earned += earned;
        self.pet.spend_needs(0.0, 0.0, feeling, m.health_cost);
    }
}
