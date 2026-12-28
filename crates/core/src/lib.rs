//! Pure deterministic pet simulation core.
//!
//! Zero workspace dependencies, zero filesystem I/O, zero Wayland/wall-clock calls.

pub mod behaviour;
pub mod buff;
pub mod item;
pub mod life;
pub mod rng;
pub mod save;
pub mod schedule;
pub mod state;
pub mod stats;
pub mod work;

use serde::{Deserialize, Serialize};

pub use buff::{BuffEffect, BuffGrant, BuffState};
pub use item::{FoodEffect, Inventory, InventoryItem, MAX_ITEM_STACK};
pub use rng::DeterministicRng;
pub use save::{CURRENT_SAVE_VERSION, SaveError, SaveFile, decode_save, encode_save, migrate_save};
pub use schedule::Schedule;
pub use state::{ActionError, World};
pub use stats::{PetState, Statistics};
pub use work::{WorkEnd, WorkKind, WorkReport, WorkSession, WorkSpec};

/// Pet condition / mood tier matching upstream VPet `IGameSave.ModeType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ModeType {
    Happy,
    #[default]
    Nomal,
    PoorCondition,
    Ill,
}

impl ModeType {
    pub const ALL: [Self; 4] = [Self::Happy, Self::Nomal, Self::PoorCondition, Self::Ill];

    /// Upstream VPet `[Flags]` bit value (`Happy=1, Nomal=2, PoorCondition=4, Ill=8`).
    #[must_use]
    pub const fn bit(self) -> u8 {
        match self {
            Self::Happy => 1,
            Self::Nomal => 2,
            Self::PoorCondition => 4,
            Self::Ill => 8,
        }
    }

    #[must_use]
    pub const fn matches_mask(self, mask: u8) -> bool {
        mask == 0 || (mask & self.bit()) != 0
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Happy => "happy",
            Self::Nomal => "nomal",
            Self::PoorCondition => "poorcondition",
            Self::Ill => "ill",
        }
    }

    #[must_use]
    pub fn parse_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "happy" => Some(Self::Happy),
            "nomal" | "normal" => Some(Self::Nomal),
            "poorcondition" | "poor_condition" | "poor" => Some(Self::PoorCondition),
            "ill" => Some(Self::Ill),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bought_food_waits_in_the_backpack_until_it_is_eaten() {
        let mut world = World::default();
        world.pet.money = 10.0;
        let food = FoodEffect {
            name: "Bun".to_owned(),
            price: 4.0,
            exp: 0.0,
            strength: 0.0,
            strength_food: 10.0,
            strength_drink: 0.0,
            feeling: 0.0,
            health: 0.0,
            likability: 0.0,
            buffs: Vec::new(),
            buff_time_mins: 0,
            category: "Meal".to_owned(),
        };
        assert_eq!(world.buy(&food, 2), Ok(2));
        assert!(world.buy(&food, 1).is_err());
        world.feed(&food, 0).unwrap();
        assert_eq!(world.inventory.count("Bun"), 1);
        assert!((world.pet.money - 2.0).abs() < 1e-9);
    }

    #[test]
    fn leveling_and_mode_derivation_follow_vpet_formulas() {
        let mut pet = PetState::new("Loris");
        assert_eq!(pet.level, 1);
        assert_eq!(pet.level_up_need(), 100.0);
        assert_eq!(pet.mode, ModeType::Nomal);

        // 100 exp -> Level 2 (`need = 300`), +300 exp -> Level 3 (`need = 500`).
        assert_eq!(pet.add_exp(420.0), 2);
        assert_eq!(pet.level, 3);
        assert!((pet.exp - 20.0).abs() < 1e-6);
        assert!((pet.likability_max - 120.0).abs() < 1e-6);

        // High feeling + high likability transitions to Happy.
        pet.likability = 85.0;
        pet.feeling = pet.feeling_max() * 0.80;
        assert_eq!(pet.cal_mode(), ModeType::Happy);

        // Severe health loss transitions to Ill.
        pet.set_health(10.0);
        assert_eq!(pet.cal_mode(), ModeType::Ill);
    }

    #[test]
    fn deterministic_tick_buff_expiry_and_feeding() {
        let mut w1 = World::new("p", "Loris", 42);
        let mut w2 = World::new("p", "Loris", 42);

        let apple = FoodEffect {
            name: "Apple".to_owned(),
            price: 15.0,
            exp: 50.0,
            strength: 20.0,
            strength_food: 40.0,
            strength_drink: 10.0,
            feeling: 15.0,
            health: 2.0,
            likability: 1.0,
            buffs: vec![BuffGrant {
                id: "Delicious1".to_owned(),
                name: "Delicious I".to_owned(),
                effect: BuffEffect {
                    food: 1.1,
                    ..BuffEffect::default()
                },
            }],
            buff_time_mins: 1,
            category: String::new(),
        };

        w1.feed(&apple, 1_000).unwrap();
        w2.feed(&apple, 1_000).unwrap();
        assert_eq!(w1.buffs.len(), 1);
        assert!((w1.pet.money - 985.0).abs() < 1e-6);
        assert!((w1.pet.store_strength_food - 22.0).abs() < 1e-6);

        for i in 0..40 {
            w1.tick(0.5, 1_000 + i);
            w2.tick(0.5, 1_000 + i);
        }
        // Identical inputs + seed produce bit-identical state & RNG progression.
        assert_eq!(w1.rng.next_u64(), w2.rng.next_u64());
        assert_eq!(w1.pet, w2.pet);
        // Stored food partially digested after 15 seconds (`store_take`).
        assert!(w1.pet.store_strength_food < 22.0);

        // Advance past `ends_at_unix = 1060` -> buff expires cleanly.
        w1.tick(0.1, 1_061);
        assert!(w1.buffs.is_empty());
    }

    #[test]
    fn save_roundtrip_and_version_migration() {
        let mut world = World::new("slot1", "Loris", 999);
        world.inventory.add("Fruit Juice", 3);
        world
            .output_positions
            .insert("eDP-1".to_owned(), (240, 760));
        let _ = world.touch();

        let save = SaveFile::from_world(&world, 1_793_000_000);
        let encoded = encode_save(&save).unwrap();
        let decoded = decode_save(&encoded).unwrap();
        assert_eq!(save, decoded);

        let restored = decoded.into_world();
        assert_eq!(restored.inventory.count("Fruit Juice"), 3);
        assert_eq!(restored.output_positions.get("eDP-1"), Some(&(240, 760)));

        // Legacy v0 migrates to v1; future v99 is rejected safely.
        let mut v0 = save.clone();
        v0.version = 0;
        v0.pet.level = 0;
        let migrated = migrate_save(v0).unwrap();
        assert_eq!(migrated.version, CURRENT_SAVE_VERSION);
        assert_eq!(migrated.pet.level, 1);

        let mut v99 = save;
        v99.version = 99;
        assert!(matches!(
            migrate_save(v99),
            Err(SaveError::UnsupportedVersion { found: 99 })
        ));
    }

    fn session(kind: WorkKind, money_base: f64, time_mins: u32) -> WorkSession {
        WorkSession::new(WorkSpec {
            name: "Task".to_owned(),
            graph: "work".to_owned(),
            kind,
            time_mins,
            money_base,
            strength_food: 2.0,
            strength_drink: 2.0,
            feeling: 1.0,
            finish_bonus: 0.5,
        })
    }

    fn run_secs(world: &mut World, secs: u32) -> Option<WorkReport> {
        (0..secs * 10).find_map(|_| world.tick(0.1, 0))
    }

    #[test]
    fn active_work_survives_save_and_old_saves_still_load() {
        let mut world = World::new("slot1", "Loris", 7);
        world
            .start_work(session(WorkKind::Work, 6.0, 1), 1)
            .unwrap();
        assert_eq!(world.tick(30.0, 0), None);

        let save = SaveFile::from_world(&world, 0);
        let restored = decode_save(&encode_save(&save).unwrap())
            .unwrap()
            .into_world();
        assert_eq!(restored.active_work, world.active_work);
        assert_eq!(restored.active_work.unwrap().remaining_secs, 30.0);

        // Saves from before the field existed simply have no active work.
        #[derive(serde::Serialize)]
        struct OldSave {
            version: u16,
            saved_at_unix: i64,
            profile: String,
            pet: PetState,
            inventory: Vec<InventoryItem>,
            buffs: Vec<BuffState>,
            schedule: Vec<()>,
            statistics: Statistics,
            rng_state: u64,
            output_positions: std::collections::BTreeMap<String, (i32, i32)>,
        }
        let old = OldSave {
            version: save.version,
            saved_at_unix: save.saved_at_unix,
            profile: save.profile,
            pet: save.pet,
            inventory: save.inventory,
            buffs: save.buffs,
            schedule: Vec::new(),
            statistics: save.statistics,
            rng_state: save.rng_state,
            output_positions: save.output_positions,
        };
        let decoded = decode_save(&rmp_serde::to_vec_named(&old).unwrap()).unwrap();
        assert_eq!(decoded.active_work, None);
    }

    #[test]
    fn work_pays_money_and_study_pays_experience() {
        for (kind, base) in [(WorkKind::Work, 10.0), (WorkKind::Study, 80.0)] {
            let mut world = World::new("p", "Loris", 7);
            world.pet.level = 30;
            world.start_work(session(kind, base, 10), 1).unwrap();
            let report = run_secs(&mut world, 600).expect("finished after 10 minutes");
            assert_eq!((report.end, report.minutes), (WorkEnd::Completed, 10));
            // 40 steps of 0.05 at most at 1.7x efficiency, plus the 50% finish bonus.
            assert!(report.earned > base * 2.0 && report.earned <= base * 2.0 * 1.7 * 1.5 + 1e-6);
            assert_eq!(world.statistics.works_completed, 1);
            if kind == WorkKind::Work {
                assert!((world.pet.money - 1000.0 - report.earned).abs() < 1e-6);
            } else {
                assert_eq!(world.pet.money, 1000.0);
                assert!(world.pet.exp >= report.earned);
            }
            assert_eq!(world.tick(0.1, 0), None);
        }
    }

    #[test]
    fn a_sick_pet_stops_and_refuses_to_work() {
        let mut world = World::new("p", "Loris", 7);
        world
            .start_work(session(WorkKind::Work, 10.0, 10), 1)
            .unwrap();
        world.pet.set_health(5.0);
        assert_eq!(world.tick(0.1, 0).unwrap().end, WorkEnd::TooIll);
        assert_eq!(world.statistics.works_completed, 0);
        assert_eq!(
            world.start_work(session(WorkKind::Work, 10.0, 10), 1),
            Err(ActionError::TooIll)
        );
        assert!(world.active_work.is_none());
    }

    #[test]
    fn starving_keeps_hurting_and_touch_trades_stamina_for_mood() {
        let mut pet = PetState::new("Loris");
        pet.strength_food = 5.0;
        pet.add_food(-20.0);
        assert_eq!((pet.strength_food, pet.health), (0.0, 85.0));
        pet.add_food(-5.0);
        assert_eq!(pet.health, 80.0);

        let mut world = World::new("p", "Loris", 7);
        assert!(world.touch());
        assert_eq!((world.pet.strength, world.pet.feeling), (98.0, 61.0));
        assert_eq!((world.pet.exp, world.pet.likability), (0.0, 0.0));
        world.pet.strength = 9.0;
        assert!(!world.touch());
    }

    #[test]
    fn buffs_only_apply_to_their_activities() {
        let focus = BuffEffect {
            activity: buff::activity::STUDY,
            experience: 1.2,
            strength_cost: 1.5,
            ..BuffEffect::default()
        };
        let vitality = BuffEffect {
            strength_max: 0.2,
            ..BuffEffect::default()
        };
        let all = [focus.clone(), focus, vitality];
        let study = BuffEffect::combined(all.iter(), buff::activity::STUDY);
        assert!((study.experience - 1.4).abs() < 1e-9);
        assert!((study.strength_cost - 2.25).abs() < 1e-9);
        let work = BuffEffect::combined(all.iter(), buff::activity::WORK);
        assert_eq!(work.experience, 1.0);
        assert!((work.strength_max - 0.2).abs() < 1e-9);
    }

    #[test]
    fn digestion_speed_does_not_depend_on_the_tick_rate() {
        let stored_after_60s = |hz: u32| {
            let mut world = World::new("p", "Loris", 7);
            world.pet.store_strength_food = 40.0;
            for _ in 0..hz * 60 {
                world.tick(1.0 / f64::from(hz), 0);
            }
            world.pet.store_strength_food
        };
        let expected = 40.0 * 0.9_f64.powi(4);
        for hz in [1, 10, 30, 60] {
            assert!((stored_after_60s(hz) - expected).abs() < 1e-9, "{hz} Hz");
        }
    }

    #[test]
    fn soak_24h_simulation_stays_bounded_and_finite() {
        let mut world = World::new("soak", "Loris", 2026);
        let meal = FoodEffect {
            name: "Meal".to_owned(),
            price: 0.0,
            exp: 25.0,
            strength: 50.0,
            strength_food: 80.0,
            strength_drink: 80.0,
            feeling: 30.0,
            health: 5.0,
            likability: 1.0,
            buffs: Vec::new(),
            buff_time_mins: 5,
            category: String::new(),
        };

        // 864,000 ticks at 10 Hz = 24 full hours of continuous desktop runtime.
        for tick in 0..864_000_u64 {
            let now = 1_800_000_000 + (tick / 10) as i64;
            if tick.is_multiple_of(36_000) {
                world.feed(&meal, now).unwrap();
            }
            world.tick(0.1, now);
        }

        assert_eq!(world.statistics.ticks_simulated, 864_000);
        assert!(world.pet.health.is_finite() && (0.0..=100.0).contains(&world.pet.health));
        assert!(world.pet.strength.is_finite() && world.pet.strength >= 0.0);
        assert!(world.pet.strength_food.is_finite() && world.pet.strength_food >= 0.0);
        assert!(world.pet.strength_drink.is_finite() && world.pet.strength_drink >= 0.0);
        assert!(world.buffs.len() <= 1);
    }
}
