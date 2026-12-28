//! Deterministic 10 Hz `World` simulation loop with injected timestamps.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{
    ModeType,
    buff::{BuffEffect, BuffState, activity},
    item::{FoodEffect, Inventory},
    life::{self, Destination, Focus, FocusEvent, Trip, TripReport},
    rng::DeterministicRng,
    schedule::{self, Package, PackageOffer, Schedule},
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
    #[error("not enough money")]
    TooExpensive,
    #[error("the pet is away on a trip")]
    Away,
    #[error("sign a {0} package first")]
    NoPackage(&'static str),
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
    pub planner: Schedule,
    /// When each food is fresh again after being eaten.
    pub satiety: BTreeMap<String, i64>,
    /// Local day number of the last daily gift.
    pub gift_day: i64,
    pub trip: Option<Trip>,
    pub focus: Option<Focus>,
    /// Gallery photos already unlocked.
    pub photos: std::collections::BTreeSet<String>,
    pub prefs: life::Prefs,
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
            planner: Schedule::default(),
            satiety: BTreeMap::new(),
            gift_day: 0,
            trip: None,
            focus: None,
            photos: std::collections::BTreeSet::new(),
            prefs: life::Prefs::default(),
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

    /// Put `count` of `food` into the backpack; returns how many are there now.
    ///
    /// # Errors
    /// Returns [`ActionError::InsufficientFunds`] when the pet cannot pay for all of them.
    pub fn buy(&mut self, food: &FoodEffect, count: u32) -> Result<u32, ActionError> {
        let cost = food.price.max(0.0) * f64::from(count);
        if cost > self.pet.money {
            return Err(ActionError::InsufficientFunds);
        }
        self.pet.money -= cost;
        self.record_purchase(&food.category, cost);
        Ok(self.inventory.add(&food.name, count))
    }

    fn record_purchase(&mut self, category: &str, cost: f64) {
        self.statistics.count("stat_betterbuy", cost);
        let category = category.to_ascii_lowercase();
        self.statistics.count(&format!("stat_bb_{category}"), cost);
    }

    /// Feed `food` from inventory if owned, otherwise purchase with `pet.money`.
    pub fn feed(&mut self, food: &FoodEffect, now_unix: i64) -> Result<u32, ActionError> {
        if !self.inventory.consume(&food.name, 1) {
            if food.price > 0.0 && self.pet.money < food.price {
                return Err(ActionError::InsufficientFunds);
            }
            self.pet.money = (self.pet.money - food.price.max(0.0)).max(0.0);
            self.record_purchase(&food.category, food.price.max(0.0));
        }

        self.note_interaction();
        // Gifts take longer to be welcome again.
        let step = if food.category.eq_ignore_ascii_case("gift") {
            2.0
        } else {
            1.5
        };
        let hours = self
            .satiety
            .get(&food.name)
            .map_or(0.0, |until| (until - now_unix).max(0) as f64 / 3600.0);
        let (body, mood) = life::eat_rates(hours, step);
        self.satiety.retain(|_, until| *until > now_unix);
        self.satiety.insert(
            food.name.clone(),
            now_unix + ((hours + step) * 3600.0) as i64,
        );
        let buff_mins = (f64::from(food.buff_time_mins) * mood).round() as u32;
        // A new buff already counts for the food that grants it.
        if buff_mins > 0 {
            for grant in &food.buffs {
                self.buffs.retain(|b| b.id != grant.id);
                self.buffs.push(BuffState::from_grant(
                    grant, &food.name, now_unix, buff_mins,
                ));
            }
        }
        self.refresh_buffs(now_unix);
        let m = self.modifiers(activity::TAKE_ITEM);
        // Buffs only strengthen benefits; side effects keep their full size.
        let gain = |value: f64, factor: f64| if value > 0.0 { value * factor } else { value };

        let gained_levels = self.pet.add_exp(gain(food.exp, m.experience * mood));
        let half_s = gain(food.strength, m.strength * body) * 0.5;
        self.pet.add_strength(half_s);
        self.pet.store_strength += half_s;

        let half_f = gain(food.strength_food, m.food * body) * 0.5;
        self.pet.add_food(half_f);
        self.pet.store_strength_food += half_f;

        let half_d = gain(food.strength_drink, m.drink * body) * 0.5;
        self.pet.add_drink(half_d);
        self.pet.store_strength_drink += half_d;

        self.pet.add_feeling(gain(food.feeling, m.feeling * mood));
        self.pet.add_health(gain(food.health, m.health * body));
        self.pet
            .add_likability(gain(food.likability, m.likability * mood));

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
        if self.trip.is_some() {
            return Err(ActionError::Away);
        }
        self.note_interaction();
        self.pet.sleeping = false;
        self.active_work = Some(session);
        Ok(())
    }

    /// Three random foods, once per local day.
    pub fn claim_daily_gift(&mut self, local_day: i64, catalog: &[String]) -> Option<Vec<String>> {
        if local_day <= self.gift_day || catalog.is_empty() {
            return None;
        }
        self.gift_day = local_day;
        self.statistics.count("eval_active_days", 1.0);
        Some(self.random_items(life::GIFT_SIZE, catalog))
    }

    /// Put `count` random entries of `catalog` into the backpack.
    fn random_items(&mut self, count: usize, catalog: &[String]) -> Vec<String> {
        if catalog.is_empty() {
            return Vec::new();
        }
        (0..count)
            .map(|_| {
                let name = catalog[(self.rng.next_u64() % catalog.len() as u64) as usize].clone();
                self.inventory.add(&name, 1);
                name
            })
            .collect()
    }

    pub fn start_trip(&mut self, to: &Destination, now_unix: i64) -> Result<(), ActionError> {
        if self.trip.is_some() {
            return Err(ActionError::Away);
        }
        if self.pet.mode == ModeType::Ill {
            return Err(ActionError::TooIll);
        }
        if self.pet.money < to.cost {
            return Err(ActionError::TooExpensive);
        }
        self.pet.money -= to.cost;
        self.cancel_work();
        self.pet.sleeping = false;
        self.focus = None;
        self.note_interaction();
        self.trip = Some(Trip {
            place: to.name.to_owned(),
            ends_at_unix: now_unix + i64::from(to.mins) * 60,
        });
        Ok(())
    }

    /// Bring the pet home early: no souvenirs, no refund.
    pub fn recall_trip(&mut self) -> bool {
        self.trip.take().is_some()
    }

    /// The report of a trip that has ended.
    pub fn finish_trip(&mut self, now_unix: i64, catalog: &[String]) -> Option<TripReport> {
        if self.trip.as_ref()?.ends_at_unix > now_unix {
            return None;
        }
        let trip = self.trip.take()?;
        let to = life::destination(&trip.place)?;
        self.note_interaction();
        self.pet.add_feeling(to.feeling);
        let _ = self.pet.add_exp(to.exp);
        Some(TripReport {
            place: trip.place,
            souvenirs: self.random_items(to.souvenirs, catalog),
        })
    }

    pub const fn toggle_focus(&mut self, now_unix: i64) -> bool {
        self.focus = if self.focus.is_some() {
            None
        } else {
            Some(Focus::start(now_unix))
        };
        self.focus.is_some()
    }

    /// Move the focus timer on when a phase is over.
    pub fn focus_step(&mut self, now_unix: i64) -> Option<FocusEvent> {
        let focus = self.focus?;
        if now_unix < focus.ends_at_unix {
            return None;
        }
        if focus.resting {
            self.focus = Some(Focus {
                resting: false,
                ends_at_unix: now_unix + i64::from(life::FOCUS_MINS) * 60,
                round: focus.round + 1,
            });
            return Some(FocusEvent::Focus);
        }
        // A finished round cheers the pet up.
        self.note_interaction();
        self.pet.add_feeling(5.0);
        let _ = self.pet.add_exp(25.0);
        if focus.round >= life::FOCUS_ROUNDS {
            self.focus = None;
            return Some(FocusEvent::Done);
        }
        self.focus = Some(Focus {
            resting: true,
            ends_at_unix: now_unix + i64::from(life::BREAK_MINS) * 60,
            round: focus.round,
        });
        Some(FocusEvent::Break)
    }

    /// Sign `offer` for the pet's level, getting back the unused part of the package it replaces.
    pub fn sign_package(&mut self, offer: &PackageOffer, now_unix: i64) -> Result<(), ActionError> {
        let level = self.pet.level;
        let price = offer.price_for(level);
        let refund = self
            .planner
            .package(offer.kind)
            .filter(|p| p.is_active(now_unix))
            .map_or(0.0, |p| p.refund(now_unix));
        if price > self.pet.money + refund {
            return Err(ActionError::TooExpensive);
        }
        let Some(slot) = self.planner.package_mut(offer.kind) else {
            return Err(ActionError::NoPackage("work or study"));
        };
        *slot = Some(Package {
            offer: offer.clone(),
            signed_level: level,
            paid: price,
            ends_at_unix: now_unix + i64::from(offer.days) * 86_400,
            auto_renew: true,
        });
        self.pet.money += refund - price;
        Ok(())
    }

    /// The activity the running schedule wants to start now. Call every tick.
    pub fn schedule_next(&mut self, dt_secs: f64) -> Option<String> {
        if !self.planner.running || self.active_work.is_some() || self.trip.is_some() {
            return None;
        }
        if self.planner.rest_secs > 0.0 {
            self.planner.rest_secs -= dt_secs;
            return None;
        }
        if self.planner.entries.is_empty() {
            self.planner.stop();
            return None;
        }
        let at = self.planner.next % self.planner.entries.len();
        self.planner.next = at + 1;
        match &self.planner.entries[at] {
            schedule::Entry::Break { mins } => {
                self.planner.rest_secs = f64::from(*mins) * 60.0;
                None
            }
            schedule::Entry::Activity(name) => Some(name.clone()),
        }
    }

    /// Start a scheduled activity. Work and study need a package that covers their level,
    /// which keeps the agency's commission. A failure stops the schedule.
    pub fn start_scheduled(
        &mut self,
        mut session: WorkSession,
        required_level: u32,
        now_unix: i64,
    ) -> Result<(), ActionError> {
        let kind = session.spec.kind;
        if kind != WorkKind::Play {
            let renew = self
                .planner
                .package(kind)
                .filter(|p| p.auto_renew && !p.is_active(now_unix))
                .map(|p| p.offer.clone());
            if let Some(offer) = renew {
                // Without the money it stays expired and is reported below.
                let _ = self.sign_package(&offer, now_unix);
            }
            let Some(package) = self
                .planner
                .package(kind)
                .filter(|p| p.is_active(now_unix))
                .filter(|p| p.offer.covers(p.signed_level) >= required_level)
            else {
                self.planner.stop();
                return Err(ActionError::NoPackage(kind.as_str()));
            };
            session.share = 1.0 - package.offer.commission;
        }
        self.start_work(session, required_level).inspect_err(|_| {
            self.planner.stop();
        })?;
        self.planner.rest_secs = schedule::BREAK_SECS;
        Ok(())
    }

    /// Stop the current activity early. What was earned so far is kept, without the bonus.
    pub fn cancel_work(&mut self) -> Option<WorkReport> {
        // Stopping by hand also stops the schedule that would start the next one.
        self.planner.stop();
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
            self.planner.stop();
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
        self.statistics.count("stat_total_time", LOGIC_PERIOD_SECS);
        let time_stat = match &self.active_work {
            Some(w) if w.spec.kind == WorkKind::Work => Some("stat_work_time"),
            Some(w) if w.spec.kind == WorkKind::Study => Some("stat_study_time"),
            None if self.pet.sleeping => Some("stat_sleep_time"),
            _ => None,
        };
        if let Some(name) = time_stat {
            self.statistics.count(name, LOGIC_PERIOD_SECS);
        }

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
        let earned = earned * work.share;
        self.pay(work.spec.kind, earned);
        work.earned += earned;
        self.pet.spend_needs(0.0, 0.0, feeling, m.health_cost);
    }
}
