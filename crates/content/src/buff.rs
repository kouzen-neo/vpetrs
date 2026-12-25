//! Food buff definitions (`text/Buff.lps`).

use std::collections::BTreeMap;

use vpet_core::{BuffEffect, BuffGrant};

use crate::{
    lang::{LangTable, clean_localized_text, contains_cjk},
    lps::LpsDocument,
};

#[derive(Debug, Clone, Default)]
pub struct BuffDatabase {
    buffs: BTreeMap<String, BuffGrant>,
}

impl BuffDatabase {
    pub fn load_lps_doc(&mut self, doc: &LpsDocument) {
        for line in &doc.lines {
            if !line.name.eq_ignore_ascii_case("buff") {
                continue;
            }
            let Some(id) = line.get("esourcekey").filter(|s| !s.is_empty()) else {
                continue;
            };
            let factor = |key: &str| line.get_f64(key).unwrap_or(1.0);
            // `Reward` applies to money and experience alike.
            let reward = factor("ereward") - 1.0;
            let effect = BuffEffect {
                activity: line
                    .get_u32("eactivity")
                    .unwrap_or(vpet_core::buff::activity::ALL),
                debuff: line
                    .get("edebuff")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true")),
                strength: factor("estrength"),
                food: factor("efood"),
                drink: factor("edrink"),
                feeling: factor("efeeling"),
                health: factor("ehealth"),
                money: factor("emoney") + reward,
                experience: factor("eexperience") + reward,
                likability: factor("elikability"),
                strength_cost: factor("estrengthcost"),
                food_cost: factor("efoodcost"),
                drink_cost: factor("edrinkcost"),
                feeling_cost: factor("efeelingcost"),
                health_cost: factor("ehealthcost"),
                strength_max: line.get_f64("estrengthmax").unwrap_or(0.0),
                feeling_max: line.get_f64("efeelingmax").unwrap_or(0.0),
            };
            self.buffs.insert(
                id.to_ascii_lowercase(),
                BuffGrant {
                    id: id.to_owned(),
                    name: line.get("ename").unwrap_or(id).to_owned(),
                    effect,
                },
            );
        }
    }

    pub fn localize(&mut self, lang: &LangTable, locale: &str) {
        let enforce_non_cjk = locale.to_ascii_lowercase().starts_with("en");
        for buff in self.buffs.values_mut() {
            let name = clean_localized_text(lang.translate(locale, &buff.name));
            buff.name = if enforce_non_cjk && contains_cjk(&name) {
                buff.id.clone()
            } else {
                name
            };
        }
    }

    /// Resolve a food's comma-separated buff list, ignoring unknown ids.
    #[must_use]
    pub fn resolve(&self, ids: &str) -> Vec<BuffGrant> {
        ids.split(',')
            .filter_map(|id| self.buffs.get(&id.trim().to_ascii_lowercase()).cloned())
            .collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.buffs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.buffs.is_empty()
    }
}
