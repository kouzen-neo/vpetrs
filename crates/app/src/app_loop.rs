//! Full `calloop` application runtime orchestrating the desktop shell, animation player,
//! simulation ticks, hot-reloaded TOML config, Unix socket IPC, StatusNotifier tray, and saves.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use calloop::{
    EventLoop, Interest, Mode, PostAction,
    channel::{self, Event as ChanEvent},
    generic::Generic,
    signals::{Signal, Signals},
    timer::{TimeoutAction, Timer},
};
use tracing::{info, warn};
use vpet_content::{
    AnimatType, AnimationIndex, AnimationSource, ContentDatabase, FoodItem, GraphType, Holiday,
    PetConfig,
};
use vpet_core::{FoodEffect, ModeType, WorkKind, WorkSession, World};
use vpet_mods::ModLoader;
use vpet_render::{
    AsyncClipLoader, BubbleRenderer, BubbleStyle, ContextMenuRenderer, FrameCache, ICON_PX,
    MenuEntry, MenuHit, MenuStyle, PAD_Y, Pixmap, RenderedMenu, card_height,
    decode_animation_source, load_icon, procedural_mascot_pixmap,
};
use vpet_wayland::{BTN_LEFT, BTN_RIGHT, LayerMode, SurfaceConfig, SurfaceEvent};

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use crate::{
    anim::{AdvanceViewport, InteractionController, classify_hit_zone, clip_cache_key},
    config::{AppConfig, ConfigWatcher},
    ipc::{IpcRequest, IpcResponse, IpcServer, StatusData},
    paths::{AppPaths, InstanceLock},
    persistence::SaveStore,
    shell::{Backend, DesktopShell},
    tray::{TrayCommand, TrayController, TrayFoodItem, TrayInventoryItem, TraySnapshot},
};

// Context menu ids. Submenus share the id of the entry that opens them; list items use
// `*_BASE + index`.
mod life;

const MENU_HIDE: u32 = 2;
const MENU_CLICK_THROUGH: u32 = 3;
const MENU_OVERLAY: u32 = 4;
const MENU_SLEEP: u32 = 5;
const MENU_SELF_CARE: u32 = 6;
const MENU_AUTO_WORK: u32 = 7;
const MENU_SNACK: u32 = 8;
const MENU_WATER: u32 = 9;
const MENU_STORE: u32 = 10;
const MENU_BACKPACK: u32 = 11;
const MENU_DANCE: u32 = 12;
const MENU_WORK: u32 = 13;
const MENU_CANCEL_WORK: u32 = 14;
const MENU_CHAT: u32 = 15;
const MENU_RELOAD: u32 = 16;
const MENU_QUIT: u32 = 17;
const MENU_SETTINGS: u32 = 18;
/// Category filter buttons of the store, one per entry of `STORE_CATEGORIES`.
const MENU_STORE_CHIP: u32 = 30;
const MENU_STORE_SEARCH: u32 = 38;
const MENU_STORE_CLEAR: u32 = 39;
const MENU_STORE_UP: u32 = 998;
const MENU_STORE_DOWN: u32 = 999;
const MENU_STORE_BASE: u32 = 1000;
const MENU_WORK_BASE: u32 = 2000;
const MENU_BACKPACK_UP: u32 = 2998;
const MENU_BACKPACK_DOWN: u32 = 2999;
const MENU_BACKPACK_BASE: u32 = 3000;
/// Feed queries of the Quick Snack and Quick Drink buttons.
const QUICK_SNACK: &str = "quick-snack";
const QUICK_DRINK: &str = "quick-drink";
/// The most a quick button spends.
const QUICK_PRICE_CAP: f64 = 30.0;
const MENU_PAGE_SIZE: usize = 12;
const SUBMENU_WIDTH: u32 = 300;

/// Store filters: label and content-pack category (empty = everything).
const STORE_CATEGORIES: [(&str, &str); 7] = [
    ("All", ""),
    ("Meals", "Meal"),
    ("Snacks", "Snack"),
    ("Drinks", "Drink"),
    ("Functional", "Functional"),
    ("Medicine", "Drug"),
    ("Gifts", "Gift"),
];

struct DesktopMenuState {
    anchor: (i32, i32),
    primary_pos: (i32, i32),
    active_submenu: Option<u32>,
    hovered_item_id: Option<u32>,
    rendered: RenderedMenu,
    food_offset: usize,
    food_category: usize,
    backpack_offset: usize,
}

#[derive(Debug, Default)]
pub struct RunOverrides {
    pub layer: Option<LayerMode>,
    pub click_through: Option<bool>,
    pub output: Option<String>,
    pub backend: Option<String>,
    pub exit_after: Option<Duration>,
    pub disable_tray: bool,
}

struct RuntimeState {
    paths: AppPaths,
    config: AppConfig,
    watcher: ConfigWatcher,
    _lock: InstanceLock,
    save_store: SaveStore,

    content: ContentDatabase,
    pet_cfg: PetConfig,
    anim_index: AnimationIndex,
    world: World,

    cache: FrameCache,
    loader: AsyncClipLoader,
    bubble_renderer: Option<BubbleRenderer>,
    theme_fonts: Vec<std::path::PathBuf>,
    bubble_style: BubbleStyle,
    fallback_sprite: Pixmap,

    menu_renderer: Option<ContextMenuRenderer>,
    menu_style: MenuStyle,
    desktop_menu: Option<DesktopMenuState>,

    anim: InteractionController,
    shell: DesktopShell,
    tray: Option<TrayController>,
    tray_meals: Arc<Vec<TrayFoodItem>>,
    tray_drinks: Arc<Vec<TrayFoodItem>>,
    tray_snacks: Arc<Vec<TrayFoodItem>>,
    tray_drugs: Arc<Vec<TrayFoodItem>>,
    tray_gifts: Arc<Vec<TrayFoodItem>>,
    tray_functional: Arc<Vec<TrayFoodItem>>,
    ai_worker: crate::ai::AiWorker,
    audio_monitor: crate::music::AudioMonitor,

    last_clip_key: String,
    last_frame_idx: usize,
    last_bubble: Option<String>,
    last_autosave: Instant,
    life: life::LifeState,
    /// Name filter of the store, typed into the desktop input box.
    food_query: String,
    /// Food pictures shrunk for the menu, `None` for unreadable ones.
    food_icons: HashMap<PathBuf, Option<Arc<Pixmap>>>,
    started_at: Instant,
    exit_after: Option<Duration>,
    shutdown_deadline: Option<Instant>,
    running: bool,
}

impl RuntimeState {
    fn start_shutdown(&mut self) {
        if self.shutdown_deadline.is_none() {
            self.anim
                .trigger_shutdown(&self.anim_index, &mut self.world);
            self.shutdown_deadline = Some(Instant::now() + Duration::from_millis(3000));
            self.refresh_visuals();
            self.shell.present();
        }
    }
    fn sync_tray(&self) {
        if let Some(tray) = &self.tray {
            let active_work = self
                .world
                .active_work
                .as_ref()
                .map(|w| (w.spec.name.clone(), (w.remaining_secs / 60.0).ceil() as u32));
            let available_works = self
                .pet_cfg
                .works
                .iter()
                .map(|w| (w.name.clone(), w.level_limit))
                .collect();
            let backpack = Arc::new(
                self.world
                    .inventory
                    .to_items()
                    .into_iter()
                    .map(|i| TrayInventoryItem {
                        name: i.id,
                        count: i.count,
                    })
                    .collect(),
            );
            tray.sync(TraySnapshot {
                title: format!(
                    "{} — Lv.{} ({})",
                    self.world.pet.name,
                    self.world.pet.level,
                    self.world.pet.mode.as_str()
                ),
                pet_level: self.world.pet.level,
                pet_money: self.world.pet.money,
                visible: self.shell.visible(),
                click_through: self.shell.click_through(),
                overlay: self.shell.layer_mode() == LayerMode::Overlay,
                sleeping: self.world.pet.sleeping,
                self_care: self.config.simulation.self_care,
                auto_work: self.config.simulation.auto_work,
                active_work,
                available_works,
                backpack,
                meals: self.tray_meals.clone(),
                drinks: self.tray_drinks.clone(),
                snacks: self.tray_snacks.clone(),
                drugs: self.tray_drugs.clone(),
                gifts: self.tray_gifts.clone(),
                functional: self.tray_functional.clone(),
                ai_enabled: self.config.ai.enabled,
            });
        }
    }

    fn apply_reloaded_config(&mut self, next: AppConfig) {
        let sprite_px = next.display.sprite_px();
        self.cache
            .set_max_bytes(next.app.cache_mb.max(16) * 1024 * 1024);
        self.anim.set_target_px(sprite_px);
        self.anim.set_auto_walk(next.display.auto_walk);
        self.shell.set_layer_mode(next.display.layer_mode());
        self.shell.set_click_through(next.display.click_through);
        if self.config.display.output != next.display.output {
            let _ = self.shell.select_output(next.display.preferred_output());
        }
        if self.config.ai != next.ai {
            self.ai_worker = crate::ai::AiWorker::spawn(next.ai.clone());
        }
        self.config = next;
        self.shell.present();
        self.sync_tray();
        info!("reloaded configuration live");
    }

    /// Buy one of `name` into the backpack, saying how it went.
    fn buy_item(&mut self, name: &str) {
        let now = unix_now();
        let Some(effect) = self
            .content
            .foods
            .get(name)
            .filter(|f| f.is_sold(now))
            .map(FoodItem::to_effect)
        else {
            return;
        };
        match self.world.buy(&effect, 1) {
            Ok(owned) => self.anim.show_bubble(
                format!("{} is in the backpack (x{owned})", effect.name),
                2_500,
            ),
            Err(err) => self.anim.show_bubble(format!("Oops! ({err})"), 3_000),
        }
        self.sync_tray();
    }

    fn feed_by_name(&mut self, query: &str) -> std::result::Result<String, String> {
        if self.world.trip.is_some() {
            return Err("the pet is away on a trip".to_owned());
        }
        let now_unix = unix_now();
        let surprise = match query {
            QUICK_SNACK => Some(self.random_treat("Snack", now_unix)),
            QUICK_DRINK => Some(self.random_treat("Drink", now_unix)),
            _ => None,
        };
        let query = match &surprise {
            Some(Some(name)) => name.as_str(),
            // Nothing affordable on sale: fall back to the free basics.
            Some(None) if query == QUICK_SNACK => "snack",
            Some(None) => "water",
            None => query,
        };
        let (effect, icon_path, graph) = if query.eq_ignore_ascii_case("water") {
            let water_icon = self
                .content
                .foods
                .get("Mineral Water")
                .or_else(|| self.content.foods.get("1L Pure Water"))
                .and_then(|f| f.image_path.clone());

            let found = self
                .content
                .foods
                .on_sale(now_unix)
                .into_iter()
                .filter(|f| f.graph == "drink" && f.name.to_lowercase().contains("water"))
                .find(|f| f.price <= self.world.pet.money)
                .or_else(|| {
                    self.content
                        .foods
                        .on_sale(now_unix)
                        .into_iter()
                        .filter(|f| f.graph == "drink")
                        .find(|f| f.price <= self.world.pet.money)
                });

            match found {
                Some(f) => (
                    f.to_effect(),
                    f.image_path.clone().or_else(|| water_icon.clone()),
                    "drink".to_owned(),
                ),
                None => (
                    FoodEffect {
                        name: "Mineral Water".to_owned(),
                        price: 0.0,
                        exp: 2.0,
                        strength: 5.0,
                        strength_food: 0.0,
                        strength_drink: 40.0,
                        feeling: 5.0,
                        health: 1.0,
                        likability: 0.5,
                        buffs: Vec::new(),
                        buff_time_mins: 0,
                        category: String::new(),
                    },
                    water_icon,
                    "drink".to_owned(),
                ),
            }
        } else if query.eq_ignore_ascii_case("drink") {
            let water_icon = self
                .content
                .foods
                .get("Mineral Water")
                .and_then(|f| f.image_path.clone());
            let found = self
                .content
                .foods
                .on_sale(now_unix)
                .into_iter()
                .filter(|f| f.graph == "drink")
                .find(|f| f.price <= self.world.pet.money);
            match found {
                Some(f) => (f.to_effect(), f.image_path.clone(), "drink".to_owned()),
                None => (
                    FoodEffect {
                        name: "Mineral Water".to_owned(),
                        price: 0.0,
                        exp: 2.0,
                        strength: 5.0,
                        strength_food: 0.0,
                        strength_drink: 40.0,
                        feeling: 5.0,
                        health: 1.0,
                        likability: 0.5,
                        buffs: Vec::new(),
                        buff_time_mins: 0,
                        category: String::new(),
                    },
                    water_icon,
                    "drink".to_owned(),
                ),
            }
        } else if query.eq_ignore_ascii_case("snack")
            || query.eq_ignore_ascii_case("food")
            || query.eq_ignore_ascii_case("meal")
            || query.eq_ignore_ascii_case("apple")
        {
            let default_snack_icon = self
                .content
                .foods
                .get("Sandwich")
                .or_else(|| self.content.foods.get("Bread"))
                .or_else(|| self.content.foods.get("Gummy"))
                .or_else(|| self.content.foods.get("Pork Jerky"))
                .and_then(|f| f.image_path.clone());

            let found = if query.eq_ignore_ascii_case("apple") {
                self.content.foods.get("Apple")
            } else {
                self.content
                    .foods
                    .on_sale(now_unix)
                    .into_iter()
                    .filter(|f| {
                        f.graph == "eat"
                            && f.category.eq_ignore_ascii_case("snack")
                            && f.image_path.is_some()
                    })
                    .find(|f| f.price <= self.world.pet.money)
                    .or_else(|| {
                        self.content
                            .foods
                            .on_sale(now_unix)
                            .into_iter()
                            .filter(|f| f.graph == "eat" && f.image_path.is_some())
                            .find(|f| f.price <= self.world.pet.money)
                    })
            };

            match found {
                Some(f) => (
                    f.to_effect(),
                    f.image_path.clone().or_else(|| default_snack_icon.clone()),
                    "eat".to_owned(),
                ),
                None => (default_snack_effect(), default_snack_icon, "eat".to_owned()),
            }
        } else if let Some(item) = self.content.foods.get(query).or_else(|| {
            let lower = query.to_ascii_lowercase();
            if lower.contains("steak") {
                self.content
                    .foods
                    .get("Sirloin")
                    .or_else(|| self.content.foods.get("Fried Sirloin"))
            } else if lower.contains("burger") {
                self.content.foods.get("Hamburger")
            } else if lower.contains("coke") {
                self.content.foods.get("Cola")
            } else if lower.contains("pasta") || lower.contains("noodle") {
                self.content.foods.get("Tomato Pasta")
            } else if lower.contains("fish") {
                self.content.foods.get("Steamed Sea Bass")
            } else {
                None
            }
        }) {
            let fallback_icon = if item.graph == "drink" {
                self.content
                    .foods
                    .get("Mineral Water")
                    .and_then(|f| f.image_path.clone())
            } else {
                self.content
                    .foods
                    .get("Sandwich")
                    .or_else(|| self.content.foods.get("Bread"))
                    .and_then(|f| f.image_path.clone())
            };
            (
                item.to_effect(),
                item.image_path.clone().or(fallback_icon),
                item.graph.clone(),
            )
        } else {
            return Err(format!("unknown food item `{query}`"));
        };

        let label = effect.name.clone();
        let in_season = self
            .content
            .foods
            .get(&label)
            .is_none_or(|f| f.is_sold(now_unix));
        if !in_season && self.world.inventory.count(&label) == 0 {
            return Err(format!("{label} is only sold around its holiday"));
        }
        let gained_levels = self
            .world
            .feed(&effect, now_unix)
            .map_err(|e| e.to_string())?;
        let msg = if graph == "drink" {
            format!("Gulp gulp... ({label})")
        } else {
            format!("Yum! ({label})")
        };
        self.anim.show_bubble(msg, 3_000);
        self.anim.on_feed(
            graph,
            Some(label.clone()),
            icon_path,
            &self.anim_index,
            &mut self.world,
        );
        if gained_levels > 0 {
            self.anim.on_level_up(&self.anim_index, &mut self.world);
        }
        self.sync_tray();
        Ok(label)
    }

    /// A random cheap (or already owned) food of `category` for the quick buttons.
    fn random_treat(&mut self, category: &str, now_unix: i64) -> Option<String> {
        let money = self.world.pet.money.min(QUICK_PRICE_CAP);
        let pool: Vec<&FoodItem> = self
            .content
            .foods
            .on_sale(now_unix)
            .into_iter()
            .filter(|f| f.category.eq_ignore_ascii_case(category))
            .filter(|f| f.price <= money || self.world.inventory.count(&f.name) > 0)
            .collect();
        if pool.is_empty() {
            return None;
        }
        let at = self.world.rng.next_index(pool.len());
        Some(pool[at].name.clone())
    }

    /// Self-care feeding, counted like the original's automatic purchases.
    fn auto_feed(&mut self, query: &str) {
        let before = self.world.pet.money;
        if self.feed_by_name(query).is_ok() {
            let spent = before - self.world.pet.money;
            self.world.statistics.count("stat_autobuy", spent.max(0.0));
        }
    }

    fn start_work_by_name(&mut self, query: Option<&str>) -> std::result::Result<String, String> {
        let work_def = if let Some(q) = query {
            self.pet_cfg
                .works
                .iter()
                .find(|w| w.name.eq_ignore_ascii_case(q) || w.graph.eq_ignore_ascii_case(q))
                .cloned()
                .ok_or_else(|| format!("unknown work/study/play task `{q}`"))?
        } else {
            self.pet_cfg
                .works
                .iter()
                .find(|w| self.world.pet.level >= w.level_limit)
                .cloned()
                .ok_or_else(|| "no available work tasks for current pet level".to_owned())?
        };

        if self.world.pet.level < work_def.level_limit {
            return Err(format!(
                "task `{}` requires level {} (current: {})",
                work_def.name, work_def.level_limit, self.world.pet.level
            ));
        }

        let session = WorkSession::new(work_def.spec.clone());
        let name = work_def.name.clone();
        let graph = work_def.graph.clone();
        self.world
            .start_work(session, work_def.level_limit)
            .map_err(|e| e.to_string())?;

        self.anim.request_state(
            crate::anim::ActionState::Working { graph },
            true,
            &self.anim_index,
            &mut self.world,
        );
        self.anim.show_bubble(format!("Started {name}!"), 3_000);
        self.sync_tray();
        Ok(name)
    }

    fn cancel_active_work(&mut self) -> bool {
        if let Some(report) = self.world.cancel_work() {
            self.anim.request_state(
                crate::anim::ActionState::Idle,
                true,
                &self.anim_index,
                &mut self.world,
            );
            self.anim.show_bubble(report.message(), 4_000);
            self.sync_tray();
            true
        } else {
            false
        }
    }

    fn status_snapshot(&self) -> StatusData {
        let (px, py) = self.shell.position();
        StatusData {
            name: self.world.pet.name.clone(),
            level: self.world.pet.level,
            exp: self.world.pet.exp,
            money: self.world.pet.money,
            strength: self.world.pet.strength,
            food: self.world.pet.strength_food,
            drink: self.world.pet.strength_drink,
            feeling: self.world.pet.feeling,
            health: self.world.pet.health,
            likability: self.world.pet.likability,
            mode: self.world.pet.mode.as_str().to_owned(),
            sleeping: self.world.pet.sleeping,
            active_work: self.world.active_work.as_ref().map(|w| w.spec.name.clone()),
            self_care: self.config.simulation.self_care,
            auto_work: self.config.simulation.auto_work,
            ai_enabled: self.config.ai.enabled,
            ai_model: self.config.ai.model.clone(),
            backend: self.shell.backend().as_str().to_owned(),
            visible: self.shell.visible(),
            click_through: self.shell.click_through(),
            layer: self.shell.layer_mode().as_str().to_owned(),
            output: self.shell.active_output_name().to_owned(),
            position: [px, py],
        }
    }

    fn handle_ipc(&mut self, req: IpcRequest) -> IpcResponse {
        match req {
            IpcRequest::Show => {
                self.shell.set_visible(true);
                self.shell.present();
                self.sync_tray();
                IpcResponse::success(serde_json::json!({ "visible": true }))
            }
            IpcRequest::Hide => {
                self.shell.set_visible(false);
                self.shell.present();
                self.sync_tray();
                IpcResponse::success(serde_json::json!({ "visible": false }))
            }
            IpcRequest::ToggleClickthrough => {
                let next = self.shell.toggle_click_through();
                self.shell.present();
                self.sync_tray();
                IpcResponse::success(serde_json::json!({ "click_through": next }))
            }
            IpcRequest::ToggleSelfCare => {
                self.config.simulation.self_care = !self.config.simulation.self_care;
                self.sync_tray();
                IpcResponse::success(
                    serde_json::json!({ "self_care": self.config.simulation.self_care }),
                )
            }
            IpcRequest::ToggleAutoWork => {
                self.config.simulation.auto_work = !self.config.simulation.auto_work;
                self.sync_tray();
                IpcResponse::success(
                    serde_json::json!({ "auto_work": self.config.simulation.auto_work }),
                )
            }
            IpcRequest::Layer { mode } => {
                let Some(parsed) = LayerMode::parse(&mode) else {
                    return IpcResponse::fail("invalid layer mode");
                };
                self.shell.set_layer_mode(parsed);
                self.shell.present();
                self.sync_tray();
                IpcResponse::success(serde_json::json!({ "layer": parsed.as_str() }))
            }
            IpcRequest::Feed { item } => match self.feed_by_name(&item) {
                Ok(fed_name) => {
                    self.refresh_visuals();
                    self.shell.present();
                    IpcResponse::success(serde_json::json!({
                        "fed": fed_name,
                        "food": self.world.pet.strength_food,
                        "drink": self.world.pet.strength_drink,
                        "money": self.world.pet.money,
                    }))
                }
                Err(msg) => IpcResponse::fail(msg),
            },
            IpcRequest::Buy { item, count } => {
                let Some(food) = self.content.foods.get(&item) else {
                    return IpcResponse::fail(format!("unknown item `{item}`"));
                };
                if !food.is_sold(unix_now()) {
                    return IpcResponse::fail(format!(
                        "{} is only sold around its holiday",
                        food.name
                    ));
                }
                let total_cost = food.price * f64::from(count);
                let Ok(in_bag) = self.world.buy(&food.to_effect(), count) else {
                    return IpcResponse::fail(format!(
                        "insufficient funds: need ${total_cost:.2}, have ${:.2}",
                        self.world.pet.money
                    ));
                };
                self.anim
                    .show_bubble(format!("Bought {count}x {}!", food.name), 3_000);
                self.sync_tray();
                IpcResponse::success(serde_json::json!({
                    "bought": food.name,
                    "count": count,
                    "total_cost": total_cost,
                    "in_bag": in_bag,
                    "money": self.world.pet.money,
                }))
            }
            IpcRequest::SetMoney { amount } => {
                if !amount.is_finite() || amount < 0.0 {
                    return IpcResponse::fail("amount must be a non-negative finite number");
                }
                self.world.pet.money = amount;
                self.sync_tray();
                IpcResponse::success(serde_json::json!({ "money": self.world.pet.money }))
            }
            IpcRequest::ListInventory => {
                let items: Vec<_> = self
                    .world
                    .inventory
                    .to_items()
                    .into_iter()
                    .map(|inv| {
                        let food_info = self.content.foods.get(&inv.id);
                        serde_json::json!({
                            "name": inv.id,
                            "count": inv.count,
                            "price": food_info.map(|f| f.price).unwrap_or(0.0),
                            "category": food_info.map(|f| f.category.as_str()).unwrap_or("Other"),
                        })
                    })
                    .collect();
                IpcResponse::success(serde_json::json!({
                    "money": self.world.pet.money,
                    "total_stacks": items.len(),
                    "items": items,
                }))
            }
            IpcRequest::Dance { loops } => {
                let count = loops.unwrap_or(3).max(1);
                self.anim.on_dance(count, &self.anim_index, &mut self.world);
                self.anim.show_bubble("Dancing to the beat! ~", 4_000);
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({
                    "dancing": true,
                    "loops": count,
                }))
            }
            IpcRequest::Sleep => {
                if !self.world.pet.sleeping {
                    self.anim.toggle_sleep(&self.anim_index, &mut self.world);
                    self.refresh_visuals();
                    self.shell.present();
                    self.sync_tray();
                }
                IpcResponse::success(serde_json::json!({ "sleeping": true }))
            }
            IpcRequest::Wake => {
                if self.world.pet.sleeping {
                    self.anim.toggle_sleep(&self.anim_index, &mut self.world);
                    self.refresh_visuals();
                    self.shell.present();
                    self.sync_tray();
                }
                IpcResponse::success(serde_json::json!({ "sleeping": false }))
            }
            IpcRequest::Say { text } => {
                self.anim.show_bubble(text, 4_500);
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({ "speaking": true }))
            }
            IpcRequest::Chat { prompt } => {
                if !self.config.ai.enabled {
                    return IpcResponse::fail("AI chat is disabled in config.toml [ai]");
                }
                self.anim.show_bubble("...", 8_000);
                self.anim.on_think(&self.anim_index, &mut self.world);
                self.refresh_visuals();
                self.shell.present();
                if self.ai_worker.ask(&prompt) {
                    IpcResponse::success(
                        serde_json::json!({ "status": "thinking", "prompt": prompt }),
                    )
                } else {
                    IpcResponse::fail("failed to dispatch prompt to AI worker")
                }
            }
            IpcRequest::FindFood { text } => {
                text.trim().clone_into(&mut self.food_query);
                self.open_store();
                let found = self.store_items().len();
                IpcResponse::success(serde_json::json!({ "found": found }))
            }
            IpcRequest::PromptInput => {
                spawn_desktop_input_prompt(
                    &self.paths.socket_path,
                    self.shell.backend(),
                    Prompt::Chat,
                );
                IpcResponse::success(serde_json::json!({ "prompt_spawned": true }))
            }
            IpcRequest::ListWorks => {
                let available: Vec<_> = self
                    .pet_cfg
                    .works
                    .iter()
                    .map(|w| {
                        serde_json::json!({
                            "name": w.name,
                            "kind": format!("{:?}", w.kind),
                            "level_required": w.level_limit,
                            "time_mins": w.time_mins,
                            "money_base": w.money_base,
                            "best_reward": w.best_reward_label(),
                        })
                    })
                    .collect();
                IpcResponse::success(serde_json::json!({
                    "active": self.world.active_work.as_ref().map(|w| &w.spec.name),
                    "works": available,
                }))
            }
            IpcRequest::Work { name } => match self.start_work_by_name(name.as_deref()) {
                Ok(started) => {
                    self.refresh_visuals();
                    self.shell.present();
                    IpcResponse::success(serde_json::json!({ "started": started }))
                }
                Err(err) => IpcResponse::fail(err),
            },
            IpcRequest::CancelWork => {
                let canceled = self.cancel_active_work();
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({ "canceled": canceled }))
            }
            IpcRequest::ListFoods { category } => {
                let cat_filter = category.as_deref().map(str::to_ascii_lowercase);
                let money = self.world.pet.money;
                let mut foods: Vec<_> = self
                    .content
                    .foods
                    .all()
                    .into_iter()
                    .filter(|f| {
                        cat_filter
                            .as_deref()
                            .is_none_or(|c| f.category.to_ascii_lowercase() == c)
                    })
                    .map(|f| {
                        serde_json::json!({
                            "name": f.name,
                            "category": f.category,
                            "price": f.price,
                            "food": f.strength_food,
                            "drink": f.strength_drink,
                            "stamina": f.strength,
                            "feeling": f.feeling,
                            "health": f.health,
                            "exp": f.exp,
                            "affordable": f.price <= money,
                        })
                    })
                    .collect();
                foods.sort_by(|a, b| {
                    let pa = a["price"].as_f64().unwrap_or(0.0);
                    let pb = b["price"].as_f64().unwrap_or(0.0);
                    pa.partial_cmp(&pb).unwrap_or(std::cmp::Ordering::Equal)
                });
                IpcResponse::success(serde_json::json!({
                    "money": money,
                    "count": foods.len(),
                    "foods": foods,
                }))
            }
            IpcRequest::SideHide { left } => {
                let bounds = self.shell.output_logical_size();
                let sprite_logical = self.shell.sprite_logical_size();
                let max_x = (bounds.0 as i32 - sprite_logical.0 as i32).max(0);
                let (px, py) = self.shell.position();
                let is_left = left.unwrap_or(px < max_x / 2);
                let offset_left = ((219_f32 * sprite_logical.0 as f32) / 500.0).round() as i32;
                let offset_right =
                    (((500.0 - 281_f32) * sprite_logical.0 as f32) / 500.0).round() as i32;
                let target_x = if is_left {
                    -offset_left
                } else {
                    max_x + offset_right
                };
                self.shell.set_position(target_x, py);
                self.world
                    .output_positions
                    .insert(self.shell.active_output_name().to_owned(), (target_x, py));
                self.anim.request_state(
                    crate::anim::ActionState::SideHide {
                        left: is_left,
                        emerging: false,
                    },
                    true,
                    &self.anim_index,
                    &mut self.world,
                );
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({
                    "side_hide": true,
                    "side": if is_left { "left" } else { "right" },
                    "position": [target_x, py],
                }))
            }
            IpcRequest::Climb { side } => {
                let bounds = self.shell.output_logical_size();
                let sprite_logical = self.shell.sprite_logical_size();
                let max_x = (bounds.0 as i32 - sprite_logical.0 as i32).max(0);
                let (px, py) = self.shell.position();
                let offset_left = ((219_f32 * sprite_logical.0 as f32) / 500.0).round() as i32;
                let offset_right =
                    (((500.0 - 281_f32) * sprite_logical.0 as f32) / 500.0).round() as i32;
                let offset_top = ((150_f32 * sprite_logical.1 as f32) / 500.0).round() as i32;

                let (kind, pos_x, pos_y) =
                    match side.as_deref().map(str::to_ascii_lowercase).as_deref() {
                        Some("left") => (crate::anim::ClimbKind::LeftWall, -offset_left, py),
                        Some("right") => {
                            (crate::anim::ClimbKind::RightWall, max_x + offset_right, py)
                        }
                        Some("top") | Some("ceiling") => {
                            let k = if px < max_x / 2 {
                                crate::anim::ClimbKind::TopCeilingRight
                            } else {
                                crate::anim::ClimbKind::TopCeilingLeft
                            };
                            (k, px, -offset_top)
                        }
                        _ => {
                            if px < max_x / 2 {
                                (crate::anim::ClimbKind::LeftWall, -offset_left, py)
                            } else {
                                (crate::anim::ClimbKind::RightWall, max_x + offset_right, py)
                            }
                        }
                    };

                self.shell.set_position(pos_x, pos_y);
                self.world
                    .output_positions
                    .insert(self.shell.active_output_name().to_owned(), (pos_x, pos_y));
                self.anim.on_climb(kind, &self.anim_index, &mut self.world);
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({
                    "climbing": true,
                    "kind": format!("{:?}", kind),
                    "position": [pos_x, pos_y],
                }))
            }
            IpcRequest::Bday => {
                self.anim.on_bday(&self.anim_index, &mut self.world);
                self.refresh_visuals();
                self.shell.present();
                IpcResponse::success(serde_json::json!({ "bday": true }))
            }
            IpcRequest::Reload => {
                let reloaded = AppConfig::load_or_default(&self.paths.config_file);
                self.apply_reloaded_config(reloaded);
                IpcResponse::success(serde_json::json!({ "reloaded": true }))
            }
            IpcRequest::Status => IpcResponse::success(self.status_snapshot()),
            IpcRequest::Quit => {
                self.start_shutdown();
                IpcResponse::success(serde_json::json!({ "quitting": true }))
            }
        }
    }

    fn handle_tray_cmd(&mut self, cmd: TrayCommand) {
        match cmd {
            TrayCommand::SetVisible(v) => {
                self.shell.set_visible(v);
                self.shell.present();
                self.sync_tray();
            }
            TrayCommand::SetClickThrough(ct) => {
                self.shell.set_click_through(ct);
                self.shell.present();
                self.sync_tray();
            }
            TrayCommand::SetOverlay(ov) => {
                self.shell.set_layer_mode(if ov {
                    LayerMode::Overlay
                } else {
                    LayerMode::Top
                });
                self.shell.present();
                self.sync_tray();
            }
            TrayCommand::ToggleSleep => {
                if self.busy_travelling() {
                    return;
                }
                self.anim.toggle_sleep(&self.anim_index, &mut self.world);
                self.refresh_visuals();
                self.shell.present();
                self.sync_tray();
            }
            TrayCommand::ToggleSelfCare => {
                let _ = self.handle_ipc(IpcRequest::ToggleSelfCare);
            }
            TrayCommand::ToggleAutoWork => {
                let _ = self.handle_ipc(IpcRequest::ToggleAutoWork);
            }
            TrayCommand::FeedSnack => {
                let _ = self.feed_by_name(QUICK_SNACK);
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::GiveWater => {
                let _ = self.feed_by_name(QUICK_DRINK);
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::BuyItem(name) => {
                self.buy_item(&name);
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::FeedItem(name) => {
                if let Err(err) = self.feed_by_name(&name) {
                    warn!(%err, "failed to feed item from tray");
                    self.anim.show_bubble(format!("Oops! ({err})"), 3_000);
                }
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::Dance => {
                if self.busy_travelling() {
                    return;
                }
                self.world.statistics.count("stat_music", 1.0);
                self.anim.on_dance(3, &self.anim_index, &mut self.world);
                self.anim.show_bubble("Dancing to the beat! ~", 4_000);
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::StartWork(name) => {
                let _ = self.start_work_by_name(Some(&name));
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::CancelWork => {
                let _ = self.cancel_active_work();
                self.refresh_visuals();
                self.shell.present();
            }
            TrayCommand::PromptAiChat => {
                spawn_desktop_input_prompt(
                    &self.paths.socket_path,
                    self.shell.backend(),
                    Prompt::Chat,
                );
            }
            TrayCommand::ReloadConfig => {
                let next = AppConfig::load_or_default(&self.paths.config_file);
                self.apply_reloaded_config(next);
            }
            TrayCommand::Quit => {
                self.start_shutdown();
            }
        }
    }

    fn open_context_menu(&mut self, anchor: (i32, i32)) {
        let (screen_w, screen_h) = self.shell.output_logical_size();
        let (pet_x, _pet_y) = self.shell.position();
        let (sw, _sh) = self.shell.sprite_logical_size();

        let menu_w = self.menu_style.width as i32;

        let menu_x = if pet_x + sw as i32 + menu_w + 12 <= screen_w as i32 {
            pet_x + sw as i32 + 12
        } else if pet_x - menu_w - 12 >= 0 {
            pet_x - menu_w - 12
        } else {
            (anchor.0 - menu_w / 2).clamp(10, (screen_w as i32 - menu_w - 10).max(10))
        };

        let menu_h = card_height(&self.build_main_entries());
        let menu_y = (anchor.1 - 20).clamp(10, (screen_h as i32 - menu_h - 10).max(10));

        self.update_menu_display(anchor, (menu_x, menu_y), None, None);
    }

    fn update_menu_display(
        &mut self,
        anchor: (i32, i32),
        primary_pos: (i32, i32),
        active_submenu: Option<u32>,
        hovered_item_id: Option<u32>,
    ) {
        let (screen_w, screen_h) = self.shell.output_logical_size();
        if active_submenu.is_some_and(|id| id == MENU_STORE || id == MENU_BACKPACK) {
            self.load_food_icons();
        }
        let prim_entries = self.build_main_entries();
        let prim_w = self.menu_style.width as i32;

        let food_offset = self.desktop_menu.as_ref().map_or(0, |m| m.food_offset);
        let food_category = self.desktop_menu.as_ref().map_or(0, |m| m.food_category);
        let backpack_offset = self.desktop_menu.as_ref().map_or(0, |m| m.backpack_offset);

        let sub_data = active_submenu.and_then(|sub_id| {
            let entries = self.build_submenu_entries(sub_id, hovered_item_id);
            if entries.is_empty() {
                return None;
            }
            let sub_w = SUBMENU_WIDTH;
            let sub_x = if primary_pos.0 + prim_w + sub_w as i32 + 8 <= screen_w as i32 {
                primary_pos.0 + prim_w - 2
            } else {
                (primary_pos.0 - sub_w as i32 + 2).max(10)
            };

            let above: i32 = prim_entries
                .iter()
                .take_while(|e| e.submenu_id != Some(sub_id))
                .map(MenuEntry::height)
                .sum();
            let max_y = (screen_h as i32 - card_height(&entries) - 10).max(10);
            let sub_y = (primary_pos.1 + PAD_Y + above - 4).clamp(10, max_y);
            Some((entries, (sub_x, sub_y), sub_w))
        });

        let menu_renderer = self.menu_renderer.get_or_insert_with(|| {
            let mut mr = ContextMenuRenderer::new();
            for font_path in self.theme_fonts.iter().take(2) {
                mr.load_font_file(font_path);
            }
            mr
        });

        let sub_arg = sub_data
            .as_ref()
            .map(|(ent, pos, w)| (ent.as_slice(), *pos, *w));

        if let Some(rendered) = menu_renderer.render_menu(
            &prim_entries,
            primary_pos,
            sub_arg,
            hovered_item_id,
            &self.menu_style,
        ) {
            let bounds = rendered.logical_bounds;
            self.shell
                .set_overlay_popup(Some((rendered.pixmap.clone(), (bounds.0, bounds.1))));
            self.shell.set_capture_input(true);
            self.shell.present();
            self.desktop_menu = Some(DesktopMenuState {
                anchor,
                primary_pos,
                active_submenu,
                hovered_item_id,
                rendered,
                food_offset,
                food_category,
                backpack_offset,
            });
        }
    }

    fn scroll_menu(&mut self, delta: i32) {
        let Some(menu) = &self.desktop_menu else {
            return;
        };
        let anchor = menu.anchor;
        let prim_pos = menu.primary_pos;
        let active_sub = menu.active_submenu;
        let hovered = menu.hovered_item_id;

        let (offset, total) = match active_sub {
            Some(MENU_STORE) => (menu.food_offset, self.store_items().len()),
            Some(MENU_BACKPACK) => (menu.backpack_offset, self.world.inventory.to_items().len()),
            _ => return,
        };
        let next = offset
            .saturating_add_signed(delta as isize)
            .min(total.saturating_sub(MENU_PAGE_SIZE));
        if next == offset {
            return;
        }
        if let Some(m) = &mut self.desktop_menu {
            if active_sub == Some(MENU_STORE) {
                m.food_offset = next;
            } else {
                m.backpack_offset = next;
            }
        }
        self.update_menu_display(anchor, prim_pos, active_sub, hovered);
    }

    /// Foods currently on sale in the selected store category, cheapest first.
    fn store_items(&self) -> Vec<&FoodItem> {
        let category = self.desktop_menu.as_ref().map_or(0, |m| m.food_category);
        let (_, wanted) = STORE_CATEGORIES[category % STORE_CATEGORIES.len()];
        let mut foods = self.content.foods.on_sale(unix_now());
        let query = self.food_query.to_lowercase();
        foods.retain(|f| {
            (wanted.is_empty() || f.category.eq_ignore_ascii_case(wanted))
                && f.name.to_lowercase().contains(&query)
        });
        foods
    }

    fn resolve_hover_submenu(
        &self,
        hovered_id: Option<u32>,
        current_sub: Option<u32>,
    ) -> Option<u32> {
        let Some(id) = hovered_id else {
            return current_sub;
        };
        match id {
            MENU_STORE
            | MENU_BACKPACK
            | MENU_WORK
            | MENU_SETTINGS
            | life::MENU_TRAVEL
            | life::MENU_SCHEDULE
            | life::MENU_AGENCY
            | life::MENU_GALLERY => Some(id),
            MENU_CLICK_THROUGH
            | MENU_OVERLAY
            | MENU_SELF_CARE
            | MENU_AUTO_WORK
            | MENU_RELOAD
            | MENU_STORE_CHIP..=MENU_STORE_CLEAR => current_sub,
            // Rows inside the daily-life submenus.
            106.. => current_sub,
            _ => None,
        }
    }

    fn on_menu_pointer_motion(&mut self, cursor: (i32, i32)) {
        let Some(menu) = &self.desktop_menu else {
            return;
        };

        let hit = menu.rendered.hit_test(cursor.0, cursor.1);
        let hovered_id = match hit {
            MenuHit::Item(id) => Some(id),
            _ => None,
        };

        let target_sub = self.resolve_hover_submenu(hovered_id, menu.active_submenu);

        if hovered_id != menu.hovered_item_id || target_sub != menu.active_submenu {
            let anchor = menu.anchor;
            let prim_pos = menu.primary_pos;
            self.update_menu_display(anchor, prim_pos, target_sub, hovered_id);
        }
    }

    fn close_context_menu(&mut self) {
        if self.desktop_menu.is_some() {
            self.desktop_menu = None;
            self.shell.set_overlay_popup(None);
            self.shell.set_capture_input(false);
            self.shell.present();
        }
    }

    /// Open the context menu next to the pet with the store already showing.
    fn open_store(&mut self) {
        self.close_context_menu();
        let anchor = self.shell.position();
        self.open_context_menu(anchor);
        if let Some(menu) = &self.desktop_menu {
            let (anchor, pos) = (menu.anchor, menu.primary_pos);
            self.update_menu_display(anchor, pos, Some(MENU_STORE), None);
        }
    }

    fn toggle_context_menu(&mut self, anchor: (i32, i32)) {
        if self.desktop_menu.is_some() {
            self.close_context_menu();
        } else {
            self.open_context_menu(anchor);
        }
    }

    fn build_main_entries(&self) -> Vec<MenuEntry> {
        const EXP: [u8; 4] = [219, 188, 127, 255];
        const FOOD: [u8; 4] = [230, 152, 117, 255];
        const DRINK: [u8; 4] = [127, 187, 179, 255];
        const STAMINA: [u8; 4] = [167, 192, 128, 255];
        const MOOD: [u8; 4] = [214, 153, 182, 255];
        const HEALTH: [u8; 4] = [230, 126, 128, 255];

        let pet = &self.world.pet;
        let stat = |label: &str, value: f64, max: f64, rgba: [u8; 4]| {
            MenuEntry::meter(label, format!("{value:.0} / {max:.0}"), value / max, rgba)
        };
        let mut entries = vec![
            MenuEntry::header(format!("{}  ·  Lv.{}", pet.name, pet.level)).subtext(
                if pet.sleeping {
                    "Asleep"
                } else {
                    mode_label(pet.mode)
                },
            ),
            stat("EXP", pet.exp, pet.level_up_need(), EXP),
            stat("Food", pet.strength_food, pet.strength_max(), FOOD),
            stat("Drink", pet.strength_drink, pet.strength_max(), DRINK),
            stat("Stamina", pet.strength, pet.strength_max(), STAMINA),
            stat("Mood", pet.feeling, pet.feeling_max(), MOOD),
            stat("Health", pet.health, 100.0, HEALTH),
        ];
        let now = unix_now();
        for buff in self
            .world
            .buffs
            .iter()
            .filter(|b| !b.name.is_empty())
            .take(3)
        {
            let mins = (buff.ends_at_unix - now).max(0) / 60 + 1;
            let sign = if buff.effect.debuff { "−" } else { "+" };
            entries.push(
                MenuEntry::info(format!("{sign} {}", buff.name)).subtext(format!("{mins} min")),
            );
        }
        entries.push(MenuEntry::separator());

        if let Some(w) = &self.world.active_work {
            let mins = (w.remaining_secs / 60.0).ceil();
            entries.push(MenuEntry::meter(
                w.spec.name.clone(),
                format!("{} · {mins:.0} min left", w.earned_label()),
                w.progress_ratio(),
                STAMINA,
            ));
            entries.push(MenuEntry::item(
                MENU_CANCEL_WORK,
                format!("Stop {}", w.spec.kind.as_str()),
            ));
        } else {
            entries.push(MenuEntry::submenu(MENU_WORK, "Work / Study / Play"));
        }
        let in_bag: u32 = self
            .world
            .inventory
            .to_items()
            .iter()
            .map(|it| it.count)
            .sum();
        entries.extend([
            MenuEntry::submenu(MENU_STORE, "Store").subtext(format!("${:.2}", pet.money)),
            MenuEntry::submenu(MENU_BACKPACK, "Backpack").subtext(in_bag.to_string()),
            MenuEntry::item(MENU_SNACK, "Quick Snack"),
            MenuEntry::item(MENU_WATER, "Quick Drink"),
            MenuEntry::separator(),
            MenuEntry::item(MENU_CHAT, "Chat...").disabled(!self.config.ai.enabled),
            MenuEntry::item(MENU_DANCE, "Dance"),
            MenuEntry::item(MENU_SLEEP, if pet.sleeping { "Wake Up" } else { "Sleep" }),
            MenuEntry::separator(),
        ]);
        self.life_main_entries(&mut entries);
        entries.extend([
            MenuEntry::separator(),
            MenuEntry::submenu(MENU_SETTINGS, "Settings"),
            MenuEntry::item(MENU_HIDE, "Hide Pet"),
            MenuEntry::item(MENU_QUIT, "Quit"),
        ]);
        entries
    }

    /// Read the pictures of every food once, the first time the store or backpack opens.
    fn load_food_icons(&mut self) {
        if !self.food_icons.is_empty() {
            return;
        }
        let now = unix_now();
        let owned = self.world.inventory.to_items();
        let foods = self.content.foods.on_sale(now).into_iter().chain(
            owned
                .iter()
                .filter_map(|item| self.content.foods.get(&item.id)),
        );
        for path in foods.filter_map(|food| food.image_path.as_ref()) {
            self.food_icons
                .entry(path.clone())
                .or_insert_with(|| load_icon(path, ICON_PX).map(Arc::new));
        }
    }

    /// Picture of `food`; a blank one keeps rows equally tall when there is none.
    fn food_icon(&self, food: Option<&FoodItem>) -> Arc<Pixmap> {
        food.and_then(|f| f.image_path.as_ref())
            .and_then(|path| self.food_icons.get(path).cloned().flatten())
            .unwrap_or_else(|| Arc::new(Pixmap::new(1, 1).expect("one pixel")))
    }

    fn price_tag(&self, food: &FoodItem) -> String {
        match self.world.inventory.count(&food.name) {
            0 => format!("${:.2}", food.price),
            owned => format!("x{owned}  ${:.2}", food.price),
        }
    }

    fn build_submenu_entries(&self, sub_id: u32, hovered_id: Option<u32>) -> Vec<MenuEntry> {
        let mut entries = Vec::new();
        match sub_id {
            MENU_STORE => {
                let foods = self.store_items();
                let menu = self.desktop_menu.as_ref();
                let category = menu.map_or(0, |m| m.food_category) % STORE_CATEGORIES.len();
                let page = page_range(menu.map_or(0, |m| m.food_offset), foods.len());
                entries.push(
                    MenuEntry::header(format!("Buy  ·  ${:.2}", self.world.pet.money))
                        .subtext(page_label(&page, foods.len())),
                );
                for (row, names) in STORE_CATEGORIES.chunks(4).enumerate() {
                    let chips = names.iter().enumerate().map(|(i, (label, _))| {
                        let at = row * 4 + i;
                        (
                            MENU_STORE_CHIP + at as u32,
                            (*label).to_owned(),
                            at == category,
                        )
                    });
                    entries.push(MenuEntry::chips(chips.collect()));
                }
                if self.food_query.is_empty() {
                    entries.push(MenuEntry::item(MENU_STORE_SEARCH, "Search..."));
                } else {
                    entries.push(
                        MenuEntry::item(MENU_STORE_CLEAR, "Clear search")
                            .subtext(format!("\"{}\"", self.food_query)),
                    );
                }
                if foods.is_empty() {
                    entries.push(MenuEntry::info("Nothing found."));
                }
                push_scroll_up(&mut entries, MENU_STORE_UP, &page);
                for idx in page.clone() {
                    let food = foods[idx];
                    entries.push(
                        MenuEntry::item(MENU_STORE_BASE + idx as u32, food.name.clone())
                            .subtext(self.price_tag(food))
                            .icon(self.food_icon(Some(food)))
                            .disabled(self.world.pet.money < food.price),
                    );
                }
                push_scroll_down(&mut entries, MENU_STORE_DOWN, &page, foods.len());
                // Filtering must not make the card jump around under the pointer, so the list
                // keeps the height of a full page with both scroll rows.
                let shown = page.len()
                    + usize::from(page.start > 0)
                    + usize::from(page.end < foods.len())
                    + usize::from(foods.is_empty());
                for _ in shown..MENU_PAGE_SIZE + 2 {
                    entries.push(MenuEntry::info("").icon(self.food_icon(None)));
                }
                let hovered = hovered_id
                    .and_then(|id| id.checked_sub(MENU_STORE_BASE))
                    .and_then(|idx| foods.get(idx as usize).copied());
                push_food_details(&mut entries, hovered);
            }
            MENU_BACKPACK => {
                let items = self.world.inventory.to_items();
                let offset = self.desktop_menu.as_ref().map_or(0, |m| m.backpack_offset);
                let page = page_range(offset, items.len());
                entries.push(
                    MenuEntry::header("Backpack · click to use")
                        .subtext(page_label(&page, items.len())),
                );
                if items.is_empty() {
                    entries.push(MenuEntry::info("Nothing here yet."));
                    entries.push(MenuEntry::info("Buy food in the Store."));
                    return entries;
                }
                push_scroll_up(&mut entries, MENU_BACKPACK_UP, &page);
                for idx in page.clone() {
                    entries.push(
                        MenuEntry::item(MENU_BACKPACK_BASE + idx as u32, items[idx].id.clone())
                            .subtext(format!("x{}", items[idx].count))
                            .icon(self.food_icon(self.content.foods.get(&items[idx].id))),
                    );
                }
                push_scroll_down(&mut entries, MENU_BACKPACK_DOWN, &page, items.len());
                let hovered = hovered_id
                    .and_then(|id| id.checked_sub(MENU_BACKPACK_BASE))
                    .and_then(|idx| items.get(idx as usize))
                    .and_then(|item| self.content.foods.get(&item.id));
                push_food_details(&mut entries, hovered);
            }
            MENU_WORK => {
                for kind in [WorkKind::Work, WorkKind::Study, WorkKind::Play] {
                    let unit = if kind == WorkKind::Work {
                        "money"
                    } else {
                        "experience"
                    };
                    entries.push(MenuEntry::header(kind.as_str()).subtext(format!("earns {unit}")));
                    for (idx, w) in self.pet_cfg.works.iter().enumerate() {
                        if w.kind != kind {
                            continue;
                        }
                        let unlocked = self.world.pet.level >= w.level_limit;
                        let sub = if unlocked {
                            format!("{} min · up to {}", w.time_mins, w.best_reward_label())
                        } else {
                            format!("needs Lv.{}", w.level_limit)
                        };
                        entries.push(
                            MenuEntry::item(MENU_WORK_BASE + idx as u32, w.name.clone())
                                .subtext(sub)
                                .disabled(!unlocked),
                        );
                    }
                }
            }
            MENU_SETTINGS => {
                let overlay = self.shell.layer_mode() == LayerMode::Overlay;
                let sim = &self.config.simulation;
                entries.extend([
                    MenuEntry::header("Settings"),
                    MenuEntry::toggle(
                        MENU_CLICK_THROUGH,
                        "Click-Through",
                        self.shell.click_through(),
                    ),
                    MenuEntry::toggle(MENU_OVERLAY, "Stay Above Fullscreen", overlay),
                    MenuEntry::toggle(MENU_SELF_CARE, "Self-Care (auto-feed)", sim.self_care),
                    MenuEntry::toggle(MENU_AUTO_WORK, "Auto-Work", sim.auto_work),
                ]);
                self.life_settings_entries(&mut entries);
                entries.extend([
                    MenuEntry::separator(),
                    MenuEntry::item(MENU_RELOAD, "Reload config.toml"),
                ]);
            }
            _ => self.life_submenu_entries(sub_id, hovered_id, &mut entries),
        }
        entries
    }

    fn handle_menu_action(&mut self, action_id: u32) {
        if self.life_menu_action(action_id) {
            return;
        }
        match action_id {
            MENU_HIDE => {
                let vis = !self.shell.visible();
                self.handle_tray_cmd(TrayCommand::SetVisible(vis));
                self.close_context_menu();
            }
            MENU_CLICK_THROUGH => {
                let ct = !self.shell.click_through();
                self.handle_tray_cmd(TrayCommand::SetClickThrough(ct));
                self.close_context_menu();
            }
            MENU_OVERLAY => {
                let ov = self.shell.layer_mode() != LayerMode::Overlay;
                self.handle_tray_cmd(TrayCommand::SetOverlay(ov));
                self.redraw_menu(action_id);
            }
            MENU_SLEEP => {
                self.handle_tray_cmd(TrayCommand::ToggleSleep);
                self.close_context_menu();
            }
            MENU_SELF_CARE => {
                self.handle_tray_cmd(TrayCommand::ToggleSelfCare);
                self.redraw_menu(action_id);
            }
            MENU_AUTO_WORK => {
                self.handle_tray_cmd(TrayCommand::ToggleAutoWork);
                self.redraw_menu(action_id);
            }
            MENU_SNACK => {
                self.handle_tray_cmd(TrayCommand::FeedSnack);
                self.close_context_menu();
            }
            MENU_WATER => {
                self.handle_tray_cmd(TrayCommand::GiveWater);
                self.close_context_menu();
            }
            MENU_DANCE => {
                self.handle_tray_cmd(TrayCommand::Dance);
                self.close_context_menu();
            }
            MENU_CANCEL_WORK => {
                self.handle_tray_cmd(TrayCommand::CancelWork);
                self.close_context_menu();
            }
            MENU_CHAT => {
                self.handle_tray_cmd(TrayCommand::PromptAiChat);
                self.close_context_menu();
            }
            MENU_RELOAD => {
                self.handle_tray_cmd(TrayCommand::ReloadConfig);
                self.close_context_menu();
            }
            MENU_QUIT => {
                self.handle_tray_cmd(TrayCommand::Quit);
                self.close_context_menu();
            }
            MENU_STORE_UP => {
                self.scroll_menu(-6);
            }
            MENU_STORE_DOWN => {
                self.scroll_menu(6);
            }
            MENU_STORE_BASE..MENU_WORK_BASE => {
                // Buying keeps the store open; the backpack is where food is eaten.
                let idx = (action_id - MENU_STORE_BASE) as usize;
                if let Some(name) = self.store_items().get(idx).map(|f| f.name.clone()) {
                    self.buy_item(&name);
                    self.refresh_visuals();
                    self.redraw_menu(action_id);
                }
            }
            MENU_WORK_BASE..MENU_BACKPACK_UP => {
                let idx = (action_id - MENU_WORK_BASE) as usize;
                if let Some(w) = self.pet_cfg.works.get(idx) {
                    let name = w.name.clone();
                    if let Err(err) = self.start_work_by_name(Some(&name)) {
                        self.anim.show_bubble(format!("Oops! ({err})"), 3_000);
                    }
                    self.refresh_visuals();
                    self.shell.present();
                }
                self.close_context_menu();
            }
            MENU_BACKPACK_UP => {
                self.scroll_menu(-6);
            }
            MENU_BACKPACK_DOWN => {
                self.scroll_menu(6);
            }
            MENU_BACKPACK_BASE.. => {
                let idx = (action_id - MENU_BACKPACK_BASE) as usize;
                let items = self.world.inventory.to_items();
                if let Some(it) = items.get(idx) {
                    let name = it.id.clone();
                    if let Err(err) = self.feed_by_name(&name) {
                        warn!(%err, "failed to feed item from backpack");
                        self.anim.show_bubble(format!("Oops! ({err})"), 3_000);
                    }
                    self.refresh_visuals();
                    self.shell.present();
                }
                self.close_context_menu();
            }
            MENU_STORE_CHIP..MENU_STORE_SEARCH => {
                if let Some(menu) = &mut self.desktop_menu {
                    menu.food_category = (action_id - MENU_STORE_CHIP) as usize;
                    menu.food_offset = 0;
                }
                self.redraw_menu(action_id);
            }
            MENU_STORE_SEARCH => {
                self.close_context_menu();
                spawn_desktop_input_prompt(
                    &self.paths.socket_path,
                    self.shell.backend(),
                    Prompt::FoodSearch,
                );
            }
            MENU_STORE_CLEAR => {
                self.food_query.clear();
                if let Some(menu) = &mut self.desktop_menu {
                    menu.food_offset = 0;
                }
                self.redraw_menu(action_id);
            }
            // Entries that only open a submenu leave the menu as it is.
            MENU_STORE | MENU_BACKPACK | MENU_WORK | MENU_SETTINGS => {}
            _ => {
                self.close_context_menu();
            }
        }
    }

    /// Show changed values in the open menu, keeping its position and submenu.
    fn redraw_menu(&mut self, hovered: u32) {
        if let Some(menu) = &self.desktop_menu {
            let (anchor, pos, submenu) = (menu.anchor, menu.primary_pos, menu.active_submenu);
            self.update_menu_display(anchor, pos, submenu, Some(hovered));
        }
    }

    fn refresh_visuals(&mut self) {
        self.loader.poll_into(&mut self.cache);
        let sprite_px = self.config.display.sprite_px();

        if let Some(active) = self.anim.active_clip() {
            let key = active.cache_key.clone();
            let frame_idx = active.frame_index;
            let source = active.source.clone();

            if !self.cache.contains(&key) {
                self.loader.request(key.clone(), source, sprite_px);
            }
            if let Some(clip) = self.cache.get(&key)
                && !clip.frames.is_empty()
            {
                let safe_idx = frame_idx % clip.frames.len();
                if self.last_clip_key != key || self.last_frame_idx != safe_idx {
                    let mut sprite = (*clip.frames[safe_idx].pixmap).clone();
                    // Only a grey shadow is left behind while the pet travels. It stays
                    // opaque so that it also shows without a compositor.
                    if self.world.trip.is_some() {
                        for px in sprite.data_mut().as_chunks_mut::<4>().0 {
                            let grey = (u16::from(px[0]) + u16::from(px[1]) + u16::from(px[2])) / 6;
                            px[..3].fill(grey as u8);
                        }
                    }
                    self.shell.set_sprite(sprite);
                    self.last_clip_key = key;
                    self.last_frame_idx = safe_idx;
                }
            }
        }

        let current_bubble = self.anim.bubble_text().map(str::to_owned);
        if current_bubble != self.last_bubble {
            let rendered = current_bubble.as_deref().and_then(|txt| {
                let renderer = self.bubble_renderer.get_or_insert_with(|| {
                    let mut br = BubbleRenderer::new();
                    for font_path in self.theme_fonts.iter().take(2) {
                        br.load_font_file(font_path);
                    }
                    br
                });
                renderer.render_bubble(txt, sprite_px.max(200), &self.bubble_style)
            });
            self.shell.set_bubble(rendered);
            self.last_bubble = current_bubble;
        }
    }
}

pub fn run_daemon(paths: AppPaths, mut config: AppConfig, overrides: RunOverrides) -> Result<()> {
    if let Some(l) = overrides.layer {
        config.display.layer = l.as_str().to_owned();
    }
    if let Some(ct) = overrides.click_through {
        config.display.click_through = ct;
    }
    if let Some(out) = overrides.output {
        config.display.output = out;
    }
    if let Some(backend) = overrides.backend {
        config.display.backend = backend;
    }
    let backends = Backend::candidates(&config.display.backend)?;

    let lock = match InstanceLock::acquire(&paths.lock_path) {
        Ok(l) => l,
        Err(_) => {
            eprintln!("vpet-rs daemon is already running.");
            eprintln!("Use `vpet-rs ctl --help` to control it, or `vpet-rs ctl quit` to stop.");
            return Ok(());
        }
    };
    // Bind Unix socket IPC immediately after holding single-instance flock so CLI clients connect right away.
    let ipc_server = IpcServer::bind(&paths.socket_path)?;
    let save_store = SaveStore::new(&paths.saves_dir);

    let content_root = paths.resolve_content_root(&config.app.content_root);
    let mut mod_loader = ModLoader::new(&content_root);
    mod_loader.add_mod_root(&paths.mods_dir);
    let mut content = mod_loader.load_all();
    content.localize(&config.pet.locale);

    let pet_cfg = content
        .pets
        .get(&config.pet.pet_id)
        .cloned()
        .or_else(|| content.pets.values().next().cloned())
        .unwrap_or_default();

    let mut anim_index = content
        .animations
        .get(&pet_cfg.id)
        .cloned()
        .unwrap_or_default();
    let is_new_year =
        [Holiday::NewYear, Holiday::SpringFestival].map(|h| h.in_season(unix_now())) != [false; 2];
    if !is_new_year {
        anim_index.remove_new_year_startup();
    }

    let seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x5650_4554, |d| d.as_nanos() as u64);

    let mut world = save_store
        .load_or_recover(&config.app.profile)
        .unwrap_or_else(|| {
            let mut w = World::new(&config.app.profile, &config.pet.name, seed);
            w.pet.mode = config.pet.parsed_start_mode();
            w
        });
    world.pet.money = world.pet.money.max(10.0);
    world.statistics.count("stat_open_times", 1.0);
    if config.pet.locale.starts_with("en") && vpet_content::contains_cjk(&world.pet.name) {
        world.pet.name = "Loris".to_owned();
    }

    let sprite_px = config.display.sprite_px();
    let mut cache = FrameCache::new(config.app.cache_mb.max(16) * 1024 * 1024);
    let mut loader = AsyncClipLoader::new();

    // Synchronously decode the initial idle clip so frame 1 shows the real pet immediately,
    // while preloading sleep/touch/raise clips asynchronously in the background worker!
    let fallback_sprite = procedural_mascot_pixmap(sprite_px)?;
    let mut initial_sprite = fallback_sprite.clone();
    if let Some(entry) = anim_index.pick(
        GraphType::Default,
        None,
        AnimatType::Single,
        world.pet.mode,
        world.rng.state(),
    ) {
        let key = clip_cache_key(entry, sprite_px);
        if let Ok(clip) = decode_animation_source(&key, &entry.source, sprite_px) {
            if let Some(first) = clip.frames.first() {
                initial_sprite = (*first.pixmap).clone();
            }
            cache.insert(clip);
        }
    }

    preload_essential_clips(&anim_index, &world, sprite_px, &cache, &mut loader);

    let (theme_fonts, bubble_style) = if let Some(theme) = content
        .themes
        .get("default")
        .or_else(|| content.themes.values().next())
    {
        let style = BubbleStyle {
            bg_rgba: theme.color_or("primarylighter", [252, 253, 255, 240]),
            border_rgba: theme.color_or("primary", [129, 212, 250, 255]),
            text_rgba: theme.color_or("primarytext", [30, 36, 48, 255]),
            font_px: 15.0,
            padding_px: 10,
            corner_radius: 10.0,
        };
        (theme.fonts.clone(), style)
    } else {
        (Vec::new(), BubbleStyle::default())
    };

    let mut event_loop: EventLoop<'static, RuntimeState> =
        EventLoop::try_new().context("failed to initialize calloop event loop")?;
    let loop_handle = event_loop.handle();

    let initial_pos = (config.display.position[0], config.display.position[1]);
    let surface_cfg = SurfaceConfig {
        namespace: "vpet-rs".to_owned(),
        preferred_output: config.display.preferred_output(),
        layer: config.display.layer_mode(),
        click_through: config.display.click_through,
        visible: true,
        initial_position: initial_pos,
    };

    let mut shell = DesktopShell::connect_and_insert(
        &backends,
        &surface_cfg,
        &initial_sprite,
        &loop_handle,
        |s: &mut RuntimeState| &mut s.shell,
    )?;

    // Restore per-output saved position if previously recorded for this monitor.
    if let Some(&saved_pos) = world.output_positions.get(shell.active_output_name()) {
        shell.set_position(saved_pos.0, saved_pos.1);
        shell.present();
    }

    // Register pre-bound Unix socket IPC (`0600` + `SO_PEERCRED`) on calloop.
    let ipc_fd = ipc_server
        .raw_fd()
        .try_clone_to_owned()
        .context("failed to duplicate IPC socket fd")?;
    loop_handle
        .insert_source(
            Generic::new(ipc_fd, Interest::READ, Mode::Level),
            move |_, _, state: &mut RuntimeState| {
                ipc_server.accept_pending(|req| state.handle_ipc(req));
                Ok(PostAction::Continue)
            },
        )
        .map_err(|e| anyhow::anyhow!("failed to register IPC source: {e}"))?;

    // Categorize food items for the tray food store once.
    let tray_meals = categorize_food_items(&content.foods, "meal");
    let tray_drinks = categorize_food_items(&content.foods, "drink");
    let tray_snacks = categorize_food_items(&content.foods, "snack");
    let tray_drugs = categorize_food_items(&content.foods, "drug");
    let tray_gifts = categorize_food_items(&content.foods, "Gift");
    let tray_functional = categorize_food_items(&content.foods, "Functional");

    // Spawn StatusNotifierItem tray (unless disabled in headless test).
    let (tray_tx, tray_rx) = channel::channel::<TrayCommand>();
    let tray = (!overrides.disable_tray).then(|| {
        TrayController::spawn(
            TraySnapshot {
                title: format!(
                    "{} — Lv.{} ({})",
                    world.pet.name,
                    world.pet.level,
                    world.pet.mode.as_str()
                ),
                pet_level: world.pet.level,
                pet_money: world.pet.money,
                visible: true,
                click_through: shell.click_through(),
                overlay: shell.layer_mode() == LayerMode::Overlay,
                sleeping: world.pet.sleeping,
                self_care: config.simulation.self_care,
                auto_work: config.simulation.auto_work,
                active_work: None,
                available_works: pet_cfg
                    .works
                    .iter()
                    .map(|w| (w.name.clone(), w.level_limit))
                    .collect(),
                backpack: Arc::new(Vec::new()),
                meals: tray_meals.clone(),
                drinks: tray_drinks.clone(),
                snacks: tray_snacks.clone(),
                drugs: tray_drugs.clone(),
                gifts: tray_gifts.clone(),
                functional: tray_functional.clone(),
                ai_enabled: config.ai.enabled,
            },
            tray_tx,
            idle_frame(&anim_index),
        )
    });
    loop_handle
        .insert_source(tray_rx, |ev, (), state: &mut RuntimeState| {
            if let ChanEvent::Msg(cmd) = ev {
                state.handle_tray_cmd(cmd);
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register tray channel: {e}"))?;

    // Register UNIX signals (`SIGUSR1` click-through, `SIGUSR2` layer, `SIGINT`/`SIGTERM` clean save+exit).
    let signals = Signals::new(&[
        Signal::SIGUSR1,
        Signal::SIGUSR2,
        Signal::SIGINT,
        Signal::SIGTERM,
    ])?;
    loop_handle
        .insert_source(signals, |ev, (), state: &mut RuntimeState| {
            match ev.signal() {
                Signal::SIGUSR1 => {
                    let _ = state.handle_ipc(IpcRequest::ToggleClickthrough);
                }
                Signal::SIGUSR2 => {
                    let next = match state.shell.layer_mode() {
                        LayerMode::Top => "overlay",
                        LayerMode::Overlay => "top",
                    };
                    let _ = state.handle_ipc(IpcRequest::Layer {
                        mode: next.to_owned(),
                    });
                }
                Signal::SIGINT | Signal::SIGTERM => {
                    info!("received termination signal; starting shutdown");
                    state.start_shutdown();
                }
                _ => {}
            }
        })
        .map_err(|e| anyhow::anyhow!("failed to register signal source: {e}"))?;

    // 10 Hz deterministic simulation + config hot-reload + autosave timer.
    let sim_hz = config.simulation.tick_hz.clamp(1, 60);
    let sim_period = Duration::from_millis((1_000 / u64::from(sim_hz)).max(16));
    loop_handle
        .insert_source(Timer::from_duration(sim_period), move |_, (), state| {
            let dt_secs = 1.0 / f64::from(state.config.simulation.tick_hz.clamp(1, 60));
            let level_before = state.world.pet.level;
            if let Some(report) = state.world.tick(dt_secs, unix_now()) {
                state.anim.request_state(
                    crate::anim::ActionState::Idle,
                    true,
                    &state.anim_index,
                    &mut state.world,
                );
                state.anim.show_bubble(report.message(), 6_000);
                state.sync_tray();
            }
            state.life_tick(dt_secs);
            if state.world.pet.level > level_before {
                state.anim.on_level_up(&state.anim_index, &mut state.world);
                state.sync_tray();
            }

            // Self-care: automatically nourish pet if hunger or thirst drops below 30%
            if state.config.simulation.self_care
                && state.world.trip.is_none()
                && !state.world.pet.sleeping
                && !matches!(state.anim.state(), crate::anim::ActionState::Eating { .. })
            {
                if state.world.pet.strength_food < 30.0
                    && state.world.pet.store_strength_food < 15.0
                {
                    state.auto_feed("snack");
                }
                if state.world.pet.strength_drink < 30.0
                    && state.world.pet.store_strength_drink < 15.0
                {
                    state.auto_feed("water");
                }
            }

            // Auto-work: automatically start best unlocked work when well-fed, idle, and healthy
            if state.config.simulation.auto_work
                && state.world.active_work.is_none()
                && state.world.trip.is_none()
                && state.world.focus.is_none()
                && !state.world.planner.running
                && !state.world.pet.sleeping
                && state.world.pet.strength_food >= 40.0
                && state.world.pet.strength_drink >= 40.0
                && state.world.pet.strength >= 30.0
                && state.world.pet.mode != vpet_core::ModeType::Ill
                && matches!(state.anim.state(), crate::anim::ActionState::Idle)
            {
                let best = state
                    .pet_cfg
                    .works
                    .iter()
                    .filter(|w| {
                        w.kind == vpet_content::WorkKind::Work
                            && state.world.pet.level >= w.level_limit
                    })
                    .max_by_key(|w| w.level_limit)
                    .or_else(|| {
                        state
                            .pet_cfg
                            .works
                            .iter()
                            .filter(|w| state.world.pet.level >= w.level_limit)
                            .max_by_key(|w| w.level_limit)
                    })
                    .map(|w| w.name.clone());

                if let Some(work_name) = best {
                    let _ = state.start_work_by_name(Some(&work_name));
                }
            }

            if let Some(reloaded) = state.watcher.check_modified() {
                state.apply_reloaded_config(reloaded);
            }

            let autosave_secs = state.config.simulation.autosave_secs.max(10);
            if state.last_autosave.elapsed() >= Duration::from_secs(autosave_secs) {
                if let Err(err) = state.save_store.save_world(&state.world) {
                    warn!(%err, "autosave failed");
                }
                state.last_autosave = Instant::now();
            }

            TimeoutAction::ToDuration(sim_period)
        })
        .map_err(|e| anyhow::anyhow!("failed to register simulation timer: {e}"))?;

    // ~30 Hz animation + pointer interaction timer (only commits when pixels/region change).
    let anim_period = Duration::from_millis(33);
    loop_handle
        .insert_source(Timer::from_duration(anim_period), move |_, (), state| {
            if let Some(limit) = state.exit_after
                && state.started_at.elapsed() >= limit
            {
                state.running = false;
                return TimeoutAction::Drop;
            }
            if state.anim.is_shutdown_ready()
                || state
                    .shutdown_deadline
                    .is_some_and(|dl| Instant::now() >= dl)
            {
                state.running = false;
                return TimeoutAction::Drop;
            }

            for ev in state.shell.drain_events() {
                match ev {
                    SurfaceEvent::PointerMotion { x, y } => {
                        if state.desktop_menu.is_some() {
                            state.on_menu_pointer_motion((x.round() as i32, y.round() as i32));
                        }
                    }
                    SurfaceEvent::Clicked { x, y, button } => {
                        let click_pos = (x.round() as i32, y.round() as i32);
                        if button == BTN_RIGHT {
                            state.toggle_context_menu(click_pos);
                        } else if button == BTN_LEFT {
                            if let Some(menu) = &state.desktop_menu {
                                match menu.rendered.hit_test(click_pos.0, click_pos.1) {
                                    MenuHit::Item(action_id) => {
                                        state.handle_menu_action(action_id);
                                    }
                                    MenuHit::InsideNoAction => {}
                                    MenuHit::Outside => {
                                        state.close_context_menu();
                                    }
                                }
                            } else {
                                let (px, py) = state.shell.position();
                                let zone = classify_hit_zone(
                                    &state.pet_cfg,
                                    state.shell.sprite_logical_size(),
                                    x - f64::from(px),
                                    y - f64::from(py),
                                );
                                if !state.busy_travelling() {
                                    state.anim.on_click_zone(
                                        zone,
                                        &state.content.texts,
                                        &state.anim_index,
                                        &mut state.world,
                                    );
                                }
                            }
                        } else if state.desktop_menu.is_some() {
                            state.close_context_menu();
                        }
                    }
                    SurfaceEvent::Axis { dy, .. } => {
                        if state.desktop_menu.is_some() {
                            let step = if dy > 0.0 { 3 } else { -3 };
                            state.scroll_menu(step);
                        }
                    }
                    SurfaceEvent::DragStarted { .. } => {
                        state.close_context_menu();
                        state
                            .anim
                            .on_drag_start(&state.anim_index, &mut state.world);
                    }
                    SurfaceEvent::Dragged { .. } => {
                        state
                            .anim
                            .on_drag_motion(&state.anim_index, &mut state.world);
                    }
                    SurfaceEvent::DragEnded { pet_x, pet_y } => {
                        let out_name = state.shell.active_output_name().to_owned();
                        let bounds = state.shell.output_logical_size();
                        let sprite_logical = state.shell.sprite_logical_size();
                        state.anim.on_drag_end(
                            &out_name,
                            (pet_x, pet_y),
                            bounds,
                            sprite_logical,
                            &state.anim_index,
                            &mut state.world,
                        );
                    }
                    _ => {}
                }
            }

            if let Some(res) = state.ai_worker.poll_reply() {
                match res.reply {
                    Ok(text) => {
                        state.world.pet.add_feeling(2.5);
                        state.world.pet.add_likability(0.8);
                        let _ = state.world.pet.add_exp(2.0);
                        state.anim.show_bubble(text, 8_000);
                        state.anim.request_state(
                            crate::anim::ActionState::Saying,
                            true,
                            &state.anim_index,
                            &mut state.world,
                        );
                    }
                    Err(err) => {
                        warn!(%err, "AI chat query failed");
                        state.anim.show_bubble(format!("Hmm? ({err})"), 4_500);
                        state.anim.request_state(
                            crate::anim::ActionState::Idle,
                            true,
                            &state.anim_index,
                            &mut state.world,
                        );
                    }
                }
                state.sync_tray();
                state.refresh_visuals();
                state.shell.present();
            }

            if let Some(status) = state.audio_monitor.poll_status()
                && status == crate::music::MusicStatus::Playing
                && matches!(state.anim.state(), crate::anim::ActionState::Idle)
                && !state.world.pet.sleeping
                && state.world.active_work.is_none()
                && state.world.trip.is_none()
                && state.world.focus.is_none()
            {
                state.world.statistics.count("stat_music", 1.0);
                state.anim.on_dance(4, &state.anim_index, &mut state.world);
                state.anim.show_bubble("Dancing to the music! ~", 4_000);
            }

            let mut pos = state.shell.position();
            let out_name = state.shell.active_output_name().to_owned();
            let bounds = state.shell.output_logical_size();
            let sprite_logical = state.shell.sprite_logical_size();

            let durs: Option<Vec<u32>> = state
                .anim
                .active_clip()
                .map(|c| c.cache_key.clone())
                .and_then(|k| state.cache.get(&k))
                .map(|clip| clip.frames.iter().map(|f| f.duration_ms).collect());

            let mut step_pos = if state.desktop_menu.is_some() || state.shell.is_dragging() {
                (pos.0, pos.1)
            } else {
                pos
            };
            state.anim.complain_if_needed(
                33,
                &state.content.texts,
                &state.anim_index,
                &mut state.world,
            );
            state.anim.advance(
                33,
                durs.as_deref(),
                &mut step_pos,
                AdvanceViewport {
                    bounds,
                    sprite_logical,
                    output_name: &out_name,
                },
                &state.anim_index,
                &mut state.world,
            );
            if !state.shell.is_dragging() && state.desktop_menu.is_none() {
                pos = step_pos;
                state.shell.set_position(pos.0, pos.1);
            }

            state.refresh_visuals();
            state.shell.present();

            TimeoutAction::ToDuration(anim_period)
        })
        .map_err(|e| anyhow::anyhow!("failed to register animation timer: {e}"))?;

    let mut anim = InteractionController::new(sprite_px, config.display.auto_walk);
    anim.request_state(
        crate::anim::ActionState::StartUp,
        true,
        &anim_index,
        &mut world,
    );
    anim.ensure_clip(&anim_index, &mut world);

    info!(
        backend = shell.backend().as_str(),
        output = %shell.active_output_name(),
        size = ?shell.output_logical_size(),
        layer = %shell.layer_mode().as_str(),
        animations = anim_index.len(),
        foods = content.foods.len(),
        socket = %paths.socket_path.display(),
        "vpet-rs daemon ready"
    );

    let watcher = ConfigWatcher::new(paths.config_file.clone());
    let ai_worker = crate::ai::AiWorker::spawn(config.ai.clone());
    let audio_monitor = crate::music::AudioMonitor::spawn();
    let mut state = RuntimeState {
        paths,
        config,
        watcher,
        _lock: lock,
        save_store,
        content,
        pet_cfg,
        anim_index,
        world,
        cache,
        loader,
        bubble_renderer: None,
        theme_fonts,
        bubble_style,
        fallback_sprite,
        menu_renderer: None,
        menu_style: MenuStyle::default(),
        desktop_menu: None,
        anim,
        shell,
        tray,
        tray_meals,
        tray_drinks,
        tray_snacks,
        tray_drugs,
        tray_gifts,
        tray_functional,
        ai_worker,
        audio_monitor,
        last_clip_key: String::new(),
        last_frame_idx: usize::MAX,
        last_bubble: None,
        last_autosave: Instant::now(),
        life: life::LifeState::default(),
        food_query: String::new(),
        food_icons: HashMap::new(),
        started_at: Instant::now(),
        exit_after: overrides.exit_after,
        shutdown_deadline: None,
        running: true,
    };
    state.sync_tray();

    while state.running && !state.shell.is_closed() {
        event_loop.dispatch(None, &mut state)?;
    }

    if let Some(mut tray) = state.tray.take() {
        tray.shutdown();
    }
    state.world.output_positions.insert(
        state.shell.active_output_name().to_owned(),
        state.shell.position(),
    );
    if let Err(err) = state.save_store.save_world(&state.world) {
        warn!(%err, "failed to save world on shutdown");
    } else {
        info!("saved world state cleanly");
    }
    let _ = &state.fallback_sprite;

    Ok(())
}

fn preload_essential_clips(
    index: &AnimationIndex,
    world: &World,
    sprite_px: u32,
    cache: &FrameCache,
    loader: &mut AsyncClipLoader,
) {
    let seed = world.rng.state();
    let mode = world.pet.mode;
    let specs = [
        (GraphType::Sleep, None, AnimatType::AStart),
        (GraphType::Sleep, None, AnimatType::BLoop),
        (GraphType::TouchHead, None, AnimatType::AStart),
        (GraphType::TouchHead, None, AnimatType::BLoop),
        (GraphType::TouchBody, None, AnimatType::AStart),
        (GraphType::RaisedDynamic, None, AnimatType::Single),
        (GraphType::Common, Some("eat"), AnimatType::Single),
        (GraphType::Common, Some("drink"), AnimatType::Single),
        (GraphType::Common, Some("gift"), AnimatType::Single),
        (GraphType::Common, Some("pinch"), AnimatType::Single),
        (GraphType::Common, Some("levelup"), AnimatType::Single),
        (GraphType::Common, Some("music"), AnimatType::AStart),
        (GraphType::Common, Some("music"), AnimatType::BLoop),
        (GraphType::SideHideLeftMain, None, AnimatType::AStart),
        (GraphType::SideHideLeftMain, None, AnimatType::BLoop),
        (GraphType::SideHideLeftMain, None, AnimatType::CEnd),
        (GraphType::SideHideLeftRise, None, AnimatType::AStart),
        (GraphType::SideHideLeftRise, None, AnimatType::BLoop),
        (GraphType::SideHideLeftRise, None, AnimatType::CEnd),
        (GraphType::SideHideRightMain, None, AnimatType::AStart),
        (GraphType::SideHideRightMain, None, AnimatType::BLoop),
        (GraphType::SideHideRightMain, None, AnimatType::CEnd),
        (GraphType::SideHideRightRise, None, AnimatType::AStart),
        (GraphType::SideHideRightRise, None, AnimatType::BLoop),
        (GraphType::SideHideRightRise, None, AnimatType::CEnd),
        (GraphType::Move, Some("climb.left"), AnimatType::BLoop),
        (GraphType::Move, Some("climb.right"), AnimatType::BLoop),
        (GraphType::Move, Some("climb.top.left"), AnimatType::BLoop),
        (GraphType::Move, Some("climb.top.right"), AnimatType::BLoop),
        (GraphType::Move, Some("fall.left"), AnimatType::BLoop),
        (GraphType::Move, Some("fall.right"), AnimatType::BLoop),
        (GraphType::Move, Some("crawl.left"), AnimatType::BLoop),
        (GraphType::Move, Some("crawl.right"), AnimatType::BLoop),
        (GraphType::Common, Some("bday"), AnimatType::BLoop),
    ];
    let items = specs.into_iter().filter_map(|(gt, name, animat)| {
        let entry = index.pick(gt, name, animat, mode, seed)?;
        Some((clip_cache_key(entry, sprite_px), entry.source.clone()))
    });
    loader.preload(items, cache, sprite_px);
}

const fn mode_label(mode: ModeType) -> &'static str {
    match mode {
        ModeType::Happy => "Happy",
        ModeType::Nomal => "Normal",
        ModeType::PoorCondition => "Poor condition",
        ModeType::Ill => "Ill",
    }
}

fn page_range(offset: usize, total: usize) -> std::ops::Range<usize> {
    let start = offset.min(total.saturating_sub(MENU_PAGE_SIZE));
    start..(start + MENU_PAGE_SIZE).min(total)
}

fn page_label(page: &std::ops::Range<usize>, total: usize) -> String {
    if total <= MENU_PAGE_SIZE {
        format!("{total} items")
    } else {
        format!("{}-{} of {total}", page.start + 1, page.end)
    }
}

fn push_scroll_up(entries: &mut Vec<MenuEntry>, id: u32, page: &std::ops::Range<usize>) {
    if page.start > 0 {
        entries.push(MenuEntry::item(id, "▲ More").subtext(page.start.to_string()));
    }
}

fn push_scroll_down(
    entries: &mut Vec<MenuEntry>,
    id: u32,
    page: &std::ops::Range<usize>,
    total: usize,
) {
    if page.end < total {
        entries.push(MenuEntry::item(id, "▼ More").subtext((total - page.end).to_string()));
    }
}

/// Footer describing the hovered food. It always has the same number of lines so that the menu
/// does not change its size while the pointer moves.
/// The first picture of the pet standing normally.
fn idle_frame(index: &AnimationIndex) -> Option<&std::path::Path> {
    index
        .entries()
        .iter()
        .find_map(|entry| match &entry.source {
            AnimationSource::PngSequence { frames, .. }
                if entry.graph_type == GraphType::Default && entry.mode == ModeType::Nomal =>
            {
                frames.first().map(|frame| frame.path.as_path())
            }
            _ => None,
        })
}

fn push_food_details(entries: &mut Vec<MenuEntry>, food: Option<&FoodItem>) {
    let mut lines = [String::new(), String::new(), String::new()];
    if let Some(food) = food {
        let effects = food.effects_label();
        let parts: Vec<_> = effects.split(" · ").collect();
        for (line, chunk) in lines.iter_mut().zip(parts.chunks(4)) {
            *line = chunk.join(" · ");
        }
        lines[2] = food.buffs_label();
    } else {
        "Point at an item for details".clone_into(&mut lines[0]);
    }
    entries.push(MenuEntry::separator());
    entries.extend(lines.map(MenuEntry::info));
}

fn categorize_food_items(
    foods: &vpet_content::FoodDatabase,
    category: &str,
) -> Arc<Vec<TrayFoodItem>> {
    let items = foods
        .on_sale(unix_now())
        .into_iter()
        .filter(|f| f.category.eq_ignore_ascii_case(category) && !f.name.trim().is_empty())
        .map(|f| TrayFoodItem {
            name: f.name.clone(),
            price: f.price,
        })
        .collect();
    Arc::new(items)
}

fn default_snack_effect() -> FoodEffect {
    FoodEffect {
        name: "Snack".to_owned(),
        price: 0.0,
        exp: 8.0,
        strength: 15.0,
        strength_food: 25.0,
        strength_drink: 15.0,
        feeling: 10.0,
        health: 1.0,
        likability: 0.5,
        buffs: Vec::new(),
        buff_time_mins: 0,
        category: String::new(),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Ask for a chat message with the first installed prompter and send it back over IPC.
/// What the text typed into the desktop input box is used for.
#[derive(Debug, Clone, Copy)]
enum Prompt {
    Chat,
    FoodSearch,
}

fn spawn_desktop_input_prompt(socket_path: &std::path::Path, backend: Backend, prompt: Prompt) {
    let (title, text) = match prompt {
        Prompt::Chat => ("VPetRS AI Chat", "Say something to Loris:"),
        Prompt::FoodSearch => ("VPetRS Store", "Search food:"),
    };
    let zenity = ["--entry", "--title", title, "--text", text];
    let kdialog = ["--title", title, "--inputbox", text];
    let fuzzel_prompt = format!("{text} ");
    let fuzzel = ["-d", "-p", fuzzel_prompt.as_str()];
    let owned = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    let zenity = ("zenity", owned(&zenity));
    let kdialog = ("kdialog", owned(&kdialog));
    let fuzzel = ("fuzzel", owned(&fuzzel));

    // fuzzel needs layer-shell, exactly like the Wayland backend.
    let prompters = match backend {
        Backend::Wayland => vec![fuzzel, zenity, kdialog],
        Backend::X11 => vec![zenity, kdialog],
    };
    let sock = socket_path.to_path_buf();
    std::thread::spawn(move || {
        let Some(out) = prompters
            .iter()
            .find_map(|(cmd, args)| std::process::Command::new(cmd).args(args).output().ok())
        else {
            warn!("no supported desktop input prompter found (fuzzel, zenity, or kdialog)");
            return;
        };
        let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if out.status.success() && !text.is_empty() {
            let req = match prompt {
                Prompt::Chat => crate::ipc::IpcRequest::Chat { prompt: text },
                Prompt::FoodSearch => crate::ipc::IpcRequest::FindFood { text },
            };
            let _ = crate::ipc::send_ipc_request(&sock, &req);
        }
    });
}
