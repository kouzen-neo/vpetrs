//! Daily life: greetings, the daily gift, trips, focus mode, the schedule, the gallery and
//! noticing that the owner is away.

use std::{fs, io::Read, path::PathBuf, process::Command};

use tracing::{info, warn};
use vpet_content::PhotoDef;
use vpet_core::{
    WorkKind, WorkSession,
    behaviour::{greeting, is_night},
    life::{self, DESTINATIONS, FocusEvent},
    schedule::Entry,
};

use super::{RuntimeState, page_label, page_range, push_scroll_down, push_scroll_up, unix_now};
use crate::anim::ActionState;
use vpet_render::MenuEntry;

pub const MENU_TRAVEL: u32 = 100;
pub const MENU_SCHEDULE: u32 = 101;
pub const MENU_AGENCY: u32 = 102;
pub const MENU_GALLERY: u32 = 103;
const MENU_FOCUS: u32 = 104;
const MENU_RECALL: u32 = 105;
const MENU_SCHEDULE_RUN: u32 = 106;
const MENU_SCHEDULE_CLEAR: u32 = 107;
const MENU_SCHEDULE_BREAK: u32 = 108;
const MENU_PREF_LIVELINESS: u32 = 110;
const MENU_PREF_NAPS: u32 = 111;
const MENU_PREF_CLOCK: u32 = 112;
const MENU_PREF_AWAY: u32 = 113;
const MENU_PREF_GIFT: u32 = 114;
const MENU_SCHEDULE_UP: u32 = 120;
const MENU_SCHEDULE_DOWN: u32 = 121;
const MENU_GALLERY_UP: u32 = 122;
const MENU_GALLERY_DOWN: u32 = 123;
const MENU_TRIP_BASE: u32 = 200;
const MENU_SCHEDULE_BASE: u32 = 300;
const MENU_AGENCY_BASE: u32 = 500;
const MENU_GALLERY_BASE: u32 = 600;
/// Ids below this belong to this module or the main menu.
const MENU_END: u32 = 990;

const BREAK_MINS: u32 = 10;

#[derive(Debug, Default)]
pub struct LifeState {
    /// The pet fell asleep because the owner stopped using the computer.
    away: bool,
    greeted: bool,
    was_night: bool,
    photo_check_in: f64,
    /// Scroll positions of the schedule and gallery menus.
    pub schedule_offset: usize,
    pub gallery_offset: usize,
}

/// Seconds east of UTC at `now`.
fn utc_offset(now: i64) -> i64 {
    // SAFETY: `localtime_r` only writes into the `tm` we own.
    unsafe {
        let time = now as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&time, &mut tm).is_null() {
            0
        } else {
            // `c_long` is 32-bit on some targets.
            #[allow(clippy::useless_conversion)]
            let offset = i64::from(tm.tm_gmtoff);
            offset
        }
    }
}

/// Unix seconds shifted to the local calendar.
pub fn local_now() -> i64 {
    let now = unix_now();
    now + utc_offset(now)
}

const fn local_hour(local: i64) -> u32 {
    (local.rem_euclid(86_400) / 3600) as u32
}

impl RuntimeState {
    /// Run on every simulation tick.
    pub(super) fn life_tick(&mut self, dt_secs: f64) {
        let now = unix_now();
        let local = local_now();
        let hour = local_hour(local);
        let prefs = self.world.prefs;
        let night = prefs.follow_clock && is_night(hour);
        let focusing = self.world.focus.is_some_and(|f| !f.resting);
        let busy = focusing || self.world.trip.is_some();
        self.anim
            .set_rhythm(prefs.liveliness, prefs.naps, night, busy);
        let idle = matches!(self.anim.state(), ActionState::Idle) && !self.world.pet.sleeping;

        if prefs.follow_clock {
            if idle && !self.life.greeted {
                self.life.greeted = true;
                self.say(greeting(hour), 4_000);
            } else if self.life.was_night && !night && idle {
                self.say(greeting(hour), 4_000);
            }
        }
        if !night || idle {
            self.life.was_night = night;
        }

        if self.anim.take_talk() && idle && self.anim.bubble_text().is_none() {
            self.small_talk();
        }

        if prefs.daily_gift && idle && self.anim.bubble_text().is_none() {
            let catalog = self.gift_catalog(now);
            if let Some(gifts) = self
                .world
                .claim_daily_gift(local.div_euclid(86_400), &catalog)
            {
                self.say(&format!("Daily gift: {}!", gifts.join(", ")), 8_000);
                self.sync_tray();
            }
        }

        if self.world.trip.is_some() {
            let catalog = self.gift_catalog(now);
            if let Some(report) = self.world.finish_trip(now, &catalog) {
                let got = report.souvenirs.join(", ");
                self.say(
                    &format!("I'm back from the {}! I brought {got}.", report.place),
                    9_000,
                );
                self.refresh_sprite();
                self.sync_tray();
            }
        }

        self.focus_tick(now);

        if let Some(name) = self.world.schedule_next(dt_secs) {
            self.start_from_schedule(&name, now);
        }

        self.away_tick();

        self.life.photo_check_in -= dt_secs;
        if self.life.photo_check_in <= 0.0 {
            self.life.photo_check_in = 30.0;
            self.unlock_photos(local);
        }
    }

    /// Redraw the pet even though its frame has not changed.
    fn refresh_sprite(&mut self) {
        self.last_clip_key.clear();
        self.refresh_visuals();
        self.shell.present();
    }

    /// Say where the pet is instead of acting while it travels.
    pub(super) fn busy_travelling(&mut self) -> bool {
        let Some(trip) = &self.world.trip else {
            return false;
        };
        let text = format!(
            "Postcard from the {}: back in {} min!",
            trip.place,
            trip.mins_left(unix_now())
        );
        self.say(&text, 4_000);
        true
    }

    pub(super) fn say(&mut self, text: &str, ms: u32) {
        self.anim.show_bubble(text, ms);
    }

    fn small_talk(&mut self) {
        let seed = self.world.rng.next_u64();
        let lines = self.content.texts.click_texts();
        if lines.is_empty() {
            return;
        }
        let line = self.content.texts.pick_click_text(
            self.world.pet.mode,
            self.world.pet.likability,
            "Nomal",
            seed,
        );
        let Some(text) = line.map(|l| l.text.clone()) else {
            return;
        };
        self.world.statistics.count("stat_say_times", 1.0);
        self.say(&text, 5_000);
        self.anim.request_state(
            ActionState::Saying,
            false,
            &self.anim_index,
            &mut self.world,
        );
    }

    fn gift_catalog(&self, now: i64) -> Vec<String> {
        self.content
            .foods
            .on_sale(now)
            .into_iter()
            .map(|f| f.name.clone())
            .collect()
    }

    fn focus_tick(&mut self, now: i64) {
        match self.world.focus_step(now) {
            Some(FocusEvent::Break) => {
                let mins = life::BREAK_MINS;
                self.say(&format!("Great focus! Take a {mins} minute break."), 9_000);
                self.stop_studying();
            }
            Some(FocusEvent::Focus) => self.say("Break is over, let's focus again!", 6_000),
            Some(FocusEvent::Done) => {
                self.say("All rounds done. You did great today!", 9_000);
                self.stop_studying();
            }
            None => {}
        }
        let focusing = self.world.focus.is_some_and(|f| !f.resting);
        if focusing
            && self.world.active_work.is_none()
            && matches!(
                self.anim.state(),
                ActionState::Idle | ActionState::Nap { .. }
            )
        {
            let graph = self
                .pet_cfg
                .works
                .iter()
                .find(|w| w.kind == vpet_content::WorkKind::Study)
                .map(|w| w.graph.clone());
            if let Some(graph) = graph {
                self.anim.request_state(
                    ActionState::Working { graph },
                    true,
                    &self.anim_index,
                    &mut self.world,
                );
            }
        }
    }

    /// Leave the study animation that focus mode started.
    fn stop_studying(&mut self) {
        if self.world.active_work.is_none()
            && matches!(self.anim.state(), ActionState::Working { .. })
        {
            self.anim
                .request_state(ActionState::Idle, true, &self.anim_index, &mut self.world);
        }
    }

    fn start_from_schedule(&mut self, name: &str, now: i64) {
        let Some(def) = self.pet_cfg.works.iter().find(|w| w.name == name).cloned() else {
            self.world.planner.stop();
            self.say(&format!("I don't know how to do {name}."), 4_000);
            return;
        };
        let graph = def.graph.clone();
        let session = WorkSession::new(def.spec.clone());
        match self.world.start_scheduled(session, def.level_limit, now) {
            Ok(()) => {
                self.anim.request_state(
                    ActionState::Working { graph },
                    true,
                    &self.anim_index,
                    &mut self.world,
                );
                self.say(&format!("Next on the schedule: {name}"), 4_000);
            }
            Err(err) => self.say(&format!("Schedule stopped: {err}."), 6_000),
        }
        self.sync_tray();
    }

    fn away_tick(&mut self) {
        let idle = self.world.prefs.notice_away && self.shell.user_idle() == Some(true);
        if idle && !self.life.away {
            if matches!(self.anim.state(), ActionState::Idle) && !self.world.pet.sleeping {
                self.life.away = self.anim.request_state(
                    ActionState::Nap { away: true },
                    true,
                    &self.anim_index,
                    &mut self.world,
                );
            }
        } else if !idle && self.life.away {
            self.life.away = false;
            self.anim.wake_nap(&self.anim_index, &mut self.world);
            self.say("Welcome back! I missed you.", 5_000);
        }
    }

    fn unlock_photos(&mut self, local: i64) {
        let new: Vec<(String, String)> = self
            .content
            .photos
            .iter()
            .filter(|p| !self.world.photos.contains(&p.id) && p.earned(&self.world, local))
            .map(|p| (p.id.clone(), p.name.clone()))
            .collect();
        let message = match new.as_slice() {
            [] => return,
            [(_, name)] => format!("New photo in the gallery: {name}"),
            many => format!("{} new photos in the gallery!", many.len()),
        };
        self.world.photos.extend(new.into_iter().map(|(id, _)| id));
        self.say(&message, 6_000);
    }

    /// Gallery order: unlocked, then buyable, then the rest.
    fn gallery(&self) -> Vec<&PhotoDef> {
        let local = local_now();
        let mut photos: Vec<&PhotoDef> = self.content.photos.iter().collect();
        photos.sort_by_key(|p| {
            if self.world.photos.contains(&p.id) {
                0
            } else if p.for_sale(&self.world, local).is_some() {
                1
            } else {
                2
            }
        });
        photos
    }

    /// Copy a photo out of its archive and show it in the system image viewer.
    fn open_photo(&mut self, photo: &PhotoDef) {
        match extract_photo(photo, &self.paths.data_dir.join("gallery")) {
            Ok(path) => {
                info!(path = %path.display(), "opening photo");
                match Command::new("xdg-open").arg(&path).spawn() {
                    Ok(mut child) => {
                        std::thread::spawn(move || child.wait());
                    }
                    Err(err) => {
                        warn!(%err, "xdg-open failed");
                        self.say(&format!("Saved to {}", path.display()), 8_000);
                    }
                }
            }
            Err(err) => {
                warn!(%err, "cannot read photo");
                self.say("I can't find that photo...", 4_000);
            }
        }
    }

    pub(super) fn life_main_entries(&self, entries: &mut Vec<MenuEntry>) {
        let now = unix_now();
        if let Some(trip) = &self.world.trip {
            entries.push(
                MenuEntry::info(format!("Away at the {}", trip.place))
                    .subtext(format!("{} min left", trip.mins_left(now))),
            );
            entries.push(MenuEntry::item(MENU_RECALL, "Call Back"));
        } else {
            entries.push(MenuEntry::submenu(MENU_TRAVEL, "Travel"));
        }
        let planner = &self.world.planner;
        entries.push(
            MenuEntry::submenu(MENU_SCHEDULE, "Schedule").subtext(if planner.running {
                "running"
            } else {
                ""
            }),
        );
        entries.push(
            MenuEntry::submenu(MENU_GALLERY, "Gallery")
                .subtext(self.world.photos.len().to_string()),
        );
        let focus = self.world.focus.map(|f| {
            let phase = if f.resting { "break" } else { "focus" };
            format!("{phase} · {} min", f.mins_left(now))
        });
        entries.push(MenuEntry::item(
            MENU_FOCUS,
            focus.map_or_else(
                || format!("Focus Mode ({} min)", life::FOCUS_MINS),
                |f| format!("Stop Focus ({f})"),
            ),
        ));
    }

    pub(super) fn life_settings_entries(&self, entries: &mut Vec<MenuEntry>) {
        let prefs = self.world.prefs;
        entries.extend([
            MenuEntry::separator(),
            MenuEntry::item(MENU_PREF_LIVELINESS, "Activity").subtext(prefs.liveliness.label()),
            MenuEntry::toggle(MENU_PREF_NAPS, "Naps On Its Own", prefs.naps),
            MenuEntry::toggle(MENU_PREF_CLOCK, "Follow The Clock", prefs.follow_clock),
            MenuEntry::toggle(MENU_PREF_AWAY, "Notice When I'm Away", prefs.notice_away),
            MenuEntry::toggle(MENU_PREF_GIFT, "Daily Gift", prefs.daily_gift),
        ]);
    }

    pub(super) fn life_submenu_entries(
        &self,
        sub_id: u32,
        hovered_id: Option<u32>,
        entries: &mut Vec<MenuEntry>,
    ) {
        let now = unix_now();
        let pet = &self.world.pet;
        match sub_id {
            MENU_TRAVEL => {
                entries.push(MenuEntry::header("Travel").subtext(format!("${:.2}", pet.money)));
                for (i, d) in DESTINATIONS.iter().enumerate() {
                    entries.push(
                        MenuEntry::item(MENU_TRIP_BASE + i as u32, d.name)
                            .subtext(format!(
                                "${:.0} · {} min · {} souvenirs",
                                d.cost, d.mins, d.souvenirs
                            ))
                            .disabled(pet.money < d.cost),
                    );
                }
            }
            MENU_SCHEDULE => {
                let planner = &self.world.planner;
                let plan: Vec<String> = planner.entries.iter().map(Entry::label).collect();
                entries
                    .push(MenuEntry::header("Schedule").subtext(format!("{} entries", plan.len())));
                for (i, label) in plan.iter().enumerate() {
                    entries.push(MenuEntry::info(format!("{}. {label}", i + 1)));
                }
                entries.push(
                    MenuEntry::item(
                        MENU_SCHEDULE_RUN,
                        if planner.running { "Stop" } else { "Start" },
                    )
                    .disabled(planner.entries.is_empty()),
                );
                entries
                    .push(MenuEntry::item(MENU_SCHEDULE_CLEAR, "Clear").disabled(plan.is_empty()));
                entries.push(MenuEntry::submenu(MENU_AGENCY, "Agency Packages"));
                entries.push(MenuEntry::separator());
                entries.push(MenuEntry::item(
                    MENU_SCHEDULE_BREAK,
                    format!("Add a {BREAK_MINS} min break"),
                ));
                let works = &self.pet_cfg.works;
                let page = page_range(self.life.schedule_offset, works.len());
                push_scroll_up(entries, MENU_SCHEDULE_UP, &page);
                for idx in page.clone() {
                    let w = &works[idx];
                    entries.push(
                        MenuEntry::item(MENU_SCHEDULE_BASE + idx as u32, format!("Add {}", w.name))
                            .subtext(w.kind.as_str())
                            .disabled(pet.level < w.level_limit),
                    );
                }
                push_scroll_down(entries, MENU_SCHEDULE_DOWN, &page, works.len());
            }
            MENU_AGENCY => {
                entries.push(
                    MenuEntry::header("Agency").subtext("needed for scheduled work and study"),
                );
                for kind in [WorkKind::Work, WorkKind::Study] {
                    if let Some(p) = self
                        .world
                        .planner
                        .package(kind)
                        .filter(|p| p.is_active(now))
                    {
                        let days = (p.ends_at_unix - now + 86_399) / 86_400;
                        entries.push(
                            MenuEntry::info(format!("{}: {}", kind.as_str(), p.offer.name))
                                .subtext(format!(
                                    "{days} d · jobs up to Lv.{}",
                                    p.offer.covers(p.signed_level)
                                )),
                        );
                    }
                }
                entries.push(MenuEntry::separator());
                for (i, offer) in self.content.packages.iter().enumerate() {
                    let price = offer.price_for(pet.level);
                    entries.push(
                        MenuEntry::item(MENU_AGENCY_BASE + i as u32, offer.name.clone()).subtext(
                            format!(
                                "{} · ${price:.0} · {} d · keeps {:.0}%",
                                offer.kind.as_str(),
                                offer.days,
                                offer.commission * 100.0
                            ),
                        ),
                    );
                }
            }
            MENU_GALLERY => {
                let local = local_now();
                let photos = self.gallery();
                let page = page_range(self.life.gallery_offset, photos.len());
                entries.push(
                    MenuEntry::header(format!(
                        "Gallery  {}/{}",
                        self.world.photos.len(),
                        photos.len()
                    ))
                    .subtext(page_label(&page, photos.len())),
                );
                push_scroll_up(entries, MENU_GALLERY_UP, &page);
                for idx in page.clone() {
                    let photo = photos[idx];
                    let owned = self.world.photos.contains(&photo.id);
                    let price = photo.for_sale(&self.world, local);
                    let sub = if owned {
                        "open".to_owned()
                    } else {
                        photo.requirement()
                    };
                    entries.push(
                        MenuEntry::item(MENU_GALLERY_BASE + idx as u32, photo.name.clone())
                            .subtext(sub)
                            .disabled(!owned && price.is_none_or(|p| pet.money < f64::from(p))),
                    );
                }
                push_scroll_down(entries, MENU_GALLERY_DOWN, &page, photos.len());
                if let Some(photo) = hovered_id
                    .and_then(|id| id.checked_sub(MENU_GALLERY_BASE))
                    .and_then(|idx| photos.get(idx as usize))
                    && !photo.desc.is_empty()
                {
                    entries.push(MenuEntry::info(
                        photo.desc.chars().take(46).collect::<String>(),
                    ));
                }
            }
            _ => {}
        }
    }

    /// Returns whether `id` belonged to these menus.
    pub(super) fn life_menu_action(&mut self, id: u32) -> bool {
        if !(MENU_TRAVEL..MENU_END).contains(&id) {
            return false;
        }
        let now = unix_now();
        match id {
            MENU_TRAVEL | MENU_SCHEDULE | MENU_AGENCY | MENU_GALLERY => {}
            MENU_FOCUS => {
                if self.world.trip.is_some() {
                    self.say("I'm still travelling!", 3_000);
                } else if self.world.toggle_focus(now) {
                    let mins = life::FOCUS_MINS;
                    self.say(&format!("Let's focus for {mins} minutes."), 5_000);
                } else {
                    self.stop_studying();
                    self.say("Focus mode off.", 3_000);
                }
                self.close_context_menu();
            }
            MENU_RECALL => {
                self.world.recall_trip();
                self.say("I'm home early.", 4_000);
                self.refresh_sprite();
                self.close_context_menu();
            }
            MENU_SCHEDULE_RUN => {
                if self.world.planner.running {
                    self.world.planner.stop();
                } else {
                    self.world.planner.running = true;
                }
                self.redraw_menu(id);
            }
            MENU_SCHEDULE_CLEAR => {
                self.world.planner.clear();
                self.redraw_menu(id);
            }
            MENU_SCHEDULE_BREAK => {
                self.world.planner.add(Entry::Break { mins: BREAK_MINS });
                self.redraw_menu(id);
            }
            MENU_PREF_LIVELINESS => {
                self.world.prefs.liveliness = self.world.prefs.liveliness.next();
                self.redraw_menu(id);
            }
            MENU_PREF_NAPS => {
                self.world.prefs.naps ^= true;
                self.redraw_menu(id);
            }
            MENU_PREF_CLOCK => {
                self.world.prefs.follow_clock ^= true;
                self.redraw_menu(id);
            }
            MENU_PREF_AWAY => {
                self.world.prefs.notice_away ^= true;
                self.redraw_menu(id);
            }
            MENU_PREF_GIFT => {
                self.world.prefs.daily_gift ^= true;
                self.redraw_menu(id);
            }
            MENU_SCHEDULE_UP | MENU_SCHEDULE_DOWN => {
                let at = &mut self.life.schedule_offset;
                *at = if id == MENU_SCHEDULE_UP {
                    at.saturating_sub(6)
                } else {
                    (*at + 6).min(self.pet_cfg.works.len())
                };
                self.redraw_menu(id);
            }
            MENU_GALLERY_UP | MENU_GALLERY_DOWN => {
                let at = &mut self.life.gallery_offset;
                *at = if id == MENU_GALLERY_UP {
                    at.saturating_sub(10)
                } else {
                    (*at + 10).min(self.content.photos.len())
                };
                self.redraw_menu(id);
            }
            MENU_TRIP_BASE..MENU_SCHEDULE_BASE => {
                if let Some(to) = DESTINATIONS.get((id - MENU_TRIP_BASE) as usize) {
                    self.stop_studying();
                    match self.world.start_trip(to, now) {
                        Ok(()) => {
                            self.anim.request_state(
                                ActionState::Idle,
                                true,
                                &self.anim_index,
                                &mut self.world,
                            );
                            self.say(&format!("Off to the {}! See you soon.", to.name), 6_000);
                            self.refresh_sprite();
                        }
                        Err(err) => self.say(&format!("Oops! ({err})"), 3_000),
                    }
                }
                self.close_context_menu();
            }
            MENU_SCHEDULE_BASE..MENU_AGENCY_BASE => {
                if let Some(w) = self.pet_cfg.works.get((id - MENU_SCHEDULE_BASE) as usize) {
                    self.world.planner.add(Entry::Activity(w.name.clone()));
                }
                self.redraw_menu(id);
            }
            MENU_AGENCY_BASE..MENU_GALLERY_BASE => {
                let offer = self.content.packages.get((id - MENU_AGENCY_BASE) as usize);
                if let Some(offer) = offer.cloned() {
                    match self.world.sign_package(&offer, now) {
                        Ok(()) => self.say(&format!("Signed: {}", offer.name), 4_000),
                        Err(err) => self.say(&format!("Oops! ({err})"), 3_000),
                    }
                    self.sync_tray();
                }
                self.redraw_menu(id);
            }
            _ => {
                let picked = self
                    .gallery()
                    .get((id.saturating_sub(MENU_GALLERY_BASE)) as usize)
                    .map(|p| (*p).clone());
                if let Some(photo) = picked {
                    if !self.world.photos.contains(&photo.id) {
                        match photo.for_sale(&self.world, local_now()) {
                            Some(price) if self.world.pet.money >= f64::from(price) => {
                                self.world.pet.money -= f64::from(price);
                                self.world.photos.insert(photo.id.clone());
                            }
                            _ => return true,
                        }
                    }
                    self.open_photo(&photo);
                }
                self.close_context_menu();
            }
        }
        true
    }
}

fn extract_photo(photo: &PhotoDef, dir: &std::path::Path) -> anyhow::Result<PathBuf> {
    let file = photo.id.replace(['/', '\\'], "_");
    let target = dir.join(file);
    if !target.is_file() {
        let mut zip = zip::ZipArchive::new(fs::File::open(&photo.archive)?)?;
        let mut bytes = Vec::new();
        zip.by_name(&photo.entry)?.read_to_end(&mut bytes)?;
        fs::create_dir_all(dir)?;
        fs::write(&target, bytes)?;
    }
    Ok(target)
}
