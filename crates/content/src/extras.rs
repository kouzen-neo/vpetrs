//! Schedule packages (`SchedulePackage`) and the photo gallery (`photo`) of the original.

use std::path::{Path, PathBuf};

use vpet_core::{WorkKind, World, schedule::PackageOffer};

use crate::{
    lang::{LangTable, clean_localized_text, contains_cjk},
    lps::{LpsDocument, LpsLine},
    season::{Holiday, civil_from_days, days_from_civil},
};

pub(crate) fn load_packages(doc: &LpsDocument, out: &mut Vec<PackageOffer>) {
    for line in &doc.lines {
        if !line.name.eq_ignore_ascii_case("SchedulePackage") {
            continue;
        }
        let Some(name) = line.get("Name") else {
            continue;
        };
        let kind = match line.get("WorkType") {
            Some("Study") => WorkKind::Study,
            _ => WorkKind::Work,
        };
        out.retain(|p| p.name != name || p.kind != kind);
        out.push(PackageOffer {
            name: name.to_owned(),
            kind,
            commission: line.get_f64("Commissions").unwrap_or(0.2).clamp(0.0, 0.9),
            level_in_need: line.get_f64("LevelInNeed").unwrap_or(1.25).max(1.0),
            days: line.get_u32("Duration").unwrap_or(7).max(1),
            price: line.get_f64("Price").unwrap_or(0.2).max(0.0),
        });
    }
}

/// One picture of the gallery and what it takes to unlock it (`Photo.UnlockCondition`).
#[derive(Debug, Clone, PartialEq)]
pub struct PhotoDef {
    /// Stable id: the archive and the file inside it.
    pub id: String,
    pub name: String,
    pub desc: String,
    /// Zip archive holding the picture.
    pub archive: PathBuf,
    pub entry: String,
    /// Never unlocked by the player.
    pub locked: bool,
    pub sell_price: Option<u32>,
    /// Buying also needs the conditions to be met.
    pub sell_both: bool,
    level: u32,
    level_max: Option<u32>,
    money: f64,
    likability: f64,
    feeling: f64,
    /// `(month, day)` from which the photo can be had for `date_offset` days.
    date: Option<(u32, u32)>,
    holiday: Option<Holiday>,
    date_offset: i64,
    stats: Vec<(String, f64)>,
}

impl PhotoDef {
    fn from_line(line: &LpsLine, file_dir: &Path) -> Option<Self> {
        let zip = line.get("zip")?;
        let entry = line.get("path")?.to_owned();
        let number = |key: &str| line.get_f64(key).unwrap_or(0.0);
        let date = line.get("ldate").and_then(|raw| {
            let (m, d) = raw.split_once('/')?;
            Some((m.trim().parse().ok()?, d.trim().parse().ok()?))
        });
        let holiday = line.get("lholiday").and_then(Holiday::parse);
        let player_birthday = line
            .get("lholiday")
            .is_some_and(|h| h.eq_ignore_ascii_case("Player_Birthday"));
        let stats = line
            .subs
            .iter()
            .filter_map(|s| {
                let name = s.name.strip_prefix("ls_")?;
                Some((name.to_owned(), s.info.trim().parse().ok()?))
            })
            .collect();
        Some(Self {
            id: format!("{zip}/{entry}"),
            name: line.get("name").unwrap_or(&entry).to_owned(),
            desc: line.get("desc").unwrap_or_default().to_owned(),
            archive: file_dir.join(format!("{zip}.zlps")),
            entry,
            // The birthday of the player is not asked for, so those stay closed.
            locked: line.get("llock").is_some()
                || line.get("llockstring").is_some()
                || player_birthday,
            sell_price: line.get_u32("lsellprice"),
            sell_both: line.get("lsellboth").is_some(),
            level: line.get_u32("llevel").unwrap_or(0),
            level_max: line.get_u32("llevelmax"),
            money: number("lmoney"),
            likability: number("llikability"),
            feeling: number("lfeeling"),
            date,
            holiday,
            date_offset: line.get_i32("ldateoffset").unwrap_or(1).max(1).into(),
            stats,
        })
    }

    const fn has_conditions(&self) -> bool {
        self.level > 0
            || self.level_max.is_some()
            || self.money > 0.0
            || self.likability > 0.0
            || self.feeling > 0.0
            || self.date.is_some()
            || self.holiday.is_some()
    }

    /// Whether the conditions are met. A photo with only a price has none to meet.
    #[must_use]
    pub fn earned(&self, world: &World, local_unix: i64) -> bool {
        if self.locked || (!self.has_conditions() && self.stats.is_empty()) {
            return false;
        }
        let pet = &world.pet;
        if pet.level < self.level
            || self.level_max.is_some_and(|max| max > pet.level_max)
            || pet.money < self.money
            || pet.likability < self.likability
            || pet.feeling < self.feeling
        {
            return false;
        }
        let today = local_unix.div_euclid(86_400);
        let within = |start: i64| (0..self.date_offset).contains(&(today - start));
        let year = civil_from_days(today).0;
        if let Some((month, day)) = self.date
            && !within(days_from_civil(year, month, day))
        {
            return false;
        }
        if let Some(holiday) = self.holiday
            && !holiday
                .date_in(year)
                .is_some_and(|(m, d)| within(days_from_civil(year, m, d)))
        {
            return false;
        }
        self.stats
            .iter()
            .all(|(name, need)| world.statistics.value(name) >= *need)
    }

    /// Whether the pet may buy it now.
    #[must_use]
    pub fn for_sale(&self, world: &World, local_unix: i64) -> Option<u32> {
        let price = self.sell_price.filter(|_| !self.locked)?;
        let allowed = !self.sell_both || self.earned(world, local_unix);
        allowed.then_some(price)
    }

    /// What is still asked for, for the gallery list.
    #[must_use]
    pub fn requirement(&self) -> String {
        if self.locked {
            return "Special event only".to_owned();
        }
        let mut parts = Vec::new();
        if self.level > 0 {
            parts.push(format!("Lv.{}", self.level));
        }
        if let Some(max) = self.level_max {
            parts.push(format!("level cap {max}"));
        }
        if self.money > 0.0 {
            parts.push(format!("${:.0} saved", self.money));
        }
        if self.likability > 0.0 {
            parts.push(format!("affection {:.0}", self.likability));
        }
        if self.feeling > 0.0 {
            parts.push(format!("mood {:.0}", self.feeling));
        }
        if let Some((month, day)) = self.date {
            parts.push(format!("on {day}/{month}"));
        }
        if self.holiday.is_some() {
            parts.push("on a holiday".to_owned());
        }
        for (name, need) in &self.stats {
            parts.push(format!("{} {need:.0}", stat_label(name)));
        }
        let conditions = parts.join(", ");
        match self.sell_price {
            Some(price) if conditions.is_empty() => format!("${price}"),
            Some(price) if self.sell_both => format!("${price} and {conditions}"),
            Some(price) => format!("${price} or {conditions}"),
            None => conditions,
        }
    }
}

fn stat_label(name: &str) -> &str {
    match name {
        "eval_active_days" => "active days",
        "stat_total_time" => "seconds together",
        "stat_work_time" => "seconds worked",
        "stat_study_time" => "seconds studied",
        "stat_sleep_time" => "seconds slept",
        "stat_move_length" => "pixels walked",
        "stat_touch_head" => "head pats",
        "stat_say_times" => "things said",
        "stat_open_times" => "launches",
        "stat_music" => "dances",
        "stat_betterbuy" => "$ spent",
        "stat_autobuy" => "auto purchases",
        "stat_bb_meal" => "$ on meals",
        "stat_bb_snack" => "$ on snacks",
        "stat_bb_drink" => "$ on drinks",
        "stat_bb_drug" => "$ on medicine",
        other => other,
    }
}

pub(crate) fn load_photos(doc: &LpsDocument, file_dir: &Path, out: &mut Vec<PhotoDef>) {
    for line in &doc.lines {
        if !line.name.eq_ignore_ascii_case("photo") {
            continue;
        }
        if let Some(photo) = PhotoDef::from_line(line, file_dir) {
            out.retain(|p| p.id != photo.id);
            out.push(photo);
        }
    }
}

/// Translate the gallery; untranslated Chinese titles become "Photo N".
pub(crate) fn localize_photos(photos: &mut [PhotoDef], lang: &LangTable, locale: &str) {
    let latin = locale.to_ascii_lowercase().starts_with("en");
    for (index, photo) in photos.iter_mut().enumerate() {
        let name = clean_localized_text(lang.translate(locale, &photo.name));
        let desc = clean_localized_text(lang.translate(locale, &photo.desc));
        photo.name = if latin && contains_cjk(&name) {
            format!("Photo {}", index + 1)
        } else {
            name
        };
        photo.desc = if latin && contains_cjk(&desc) {
            String::new()
        } else {
            desc
        };
    }
}

pub(crate) fn localize_packages(packages: &mut [PackageOffer], lang: &LangTable, locale: &str) {
    let latin = locale.to_ascii_lowercase().starts_with("en");
    for (index, offer) in packages.iter_mut().enumerate() {
        let name = clean_localized_text(lang.translate(locale, &offer.name));
        offer.name = if latin && contains_cjk(&name) {
            format!("{} package {}", offer.kind.as_str(), index + 1)
        } else {
            name
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn photos_unlock_by_statistics_or_money() {
        let doc = LpsDocument::parse(
            "photo:|zip#a:|path#1.png:|name#One:|lsellprice#500:|ls_stat_study_time#100:|\n\
             photo:|zip#a:|path#2.png:|name#Two:|lsellprice#10:|\n\
             photo:|zip#a:|path#3.png:|name#Xmas:|lholiday#Christmas:|ldateoffset#7:|\n",
        );
        let mut photos = Vec::new();
        load_photos(&doc, Path::new("file"), &mut photos);
        assert_eq!(photos.len(), 3);
        let mut world = World::new("p", "Loris", 1);
        let dec_26 = days_from_civil(2026, 12, 26) * 86_400;
        assert!(!photos[0].earned(&world, dec_26));
        world.statistics.count("stat_study_time", 150.0);
        assert!(photos[0].earned(&world, dec_26));
        assert!(!photos[1].earned(&world, dec_26));
        assert_eq!(photos[1].for_sale(&world, dec_26), Some(10));
        assert!(photos[2].earned(&world, dec_26));
        assert!(!photos[2].earned(&world, dec_26 - 2 * 86_400));
        assert_eq!(photos[0].requirement(), "$500 or seconds studied 100");
    }
}
