//! StatusNotifierItem (`ksni`) system tray menu for waybar.

use std::{path::Path, sync::Arc};

use calloop::channel::Sender;
use ksni::blocking::{Handle, TrayMethods};
use tracing::warn;
use vpet_render::{
    FilterQuality, Pixmap, PixmapPaint, Transform, load_icon, procedural_mascot_pixmap,
};

const ICON_SIZE: u32 = 64;

#[derive(Debug, Clone)]
pub enum TrayCommand {
    SetVisible(bool),
    SetClickThrough(bool),
    SetOverlay(bool),
    ToggleSleep,
    ToggleSelfCare,
    ToggleAutoWork,
    BuyItem(String),
    FeedSnack,
    GiveWater,
    FeedItem(String),
    Dance,
    StartWork(String),
    CancelWork,
    PromptAiChat,
    ReloadConfig,
    Quit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrayFoodItem {
    pub name: String,
    pub price: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TrayInventoryItem {
    pub name: String,
    pub count: u32,
}

#[derive(Debug, Clone)]
pub struct TraySnapshot {
    pub title: String,
    pub pet_level: u32,
    pub pet_money: f64,
    pub visible: bool,
    pub click_through: bool,
    pub overlay: bool,
    pub sleeping: bool,
    pub self_care: bool,
    pub auto_work: bool,
    pub active_work: Option<(String, u32)>,
    pub available_works: Vec<(String, u32)>,
    pub backpack: Arc<Vec<TrayInventoryItem>>,
    pub meals: Arc<Vec<TrayFoodItem>>,
    pub drinks: Arc<Vec<TrayFoodItem>>,
    pub snacks: Arc<Vec<TrayFoodItem>>,
    pub drugs: Arc<Vec<TrayFoodItem>>,
    pub gifts: Arc<Vec<TrayFoodItem>>,
    pub functional: Arc<Vec<TrayFoodItem>>,
    pub ai_enabled: bool,
}

impl Default for TraySnapshot {
    fn default() -> Self {
        Self {
            title: "VPetRS".to_owned(),
            pet_level: 1,
            pet_money: 0.0,
            visible: true,
            click_through: false,
            overlay: false,
            sleeping: false,
            self_care: true,
            auto_work: false,
            active_work: None,
            available_works: Vec::new(),
            backpack: Arc::new(Vec::new()),
            meals: Arc::new(Vec::new()),
            drinks: Arc::new(Vec::new()),
            snacks: Arc::new(Vec::new()),
            drugs: Arc::new(Vec::new()),
            gifts: Arc::new(Vec::new()),
            functional: Arc::new(Vec::new()),
            ai_enabled: true,
        }
    }
}

struct VPetTray {
    snap: TraySnapshot,
    tx: Sender<TrayCommand>,
    icon_argb: Vec<u8>,
}

impl ksni::Tray for VPetTray {
    fn id(&self) -> String {
        "vpet-rs".to_owned()
    }

    fn title(&self) -> String {
        self.snap.title.clone()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        vec![ksni::Icon {
            width: ICON_SIZE as i32,
            height: ICON_SIZE as i32,
            data: self.icon_argb.clone(),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let next = !self.snap.visible;
        let _ = self.tx.send(TrayCommand::SetVisible(next));
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{CheckmarkItem, MenuItem, StandardItem, SubMenu};

        let mut items = vec![
            StandardItem {
                label: self.snap.title.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            CheckmarkItem {
                label: "Show Pet".to_owned(),
                checked: self.snap.visible,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::SetVisible(!this.snap.visible));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Click-Through".to_owned(),
                checked: self.snap.click_through,
                activate: Box::new(|this: &mut Self| {
                    let _ = this
                        .tx
                        .send(TrayCommand::SetClickThrough(!this.snap.click_through));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Stay Above Fullscreen".to_owned(),
                checked: self.snap.overlay,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::SetOverlay(!this.snap.overlay));
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Sleeping".to_owned(),
                checked: self.snap.sleeping,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ToggleSleep);
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Self-Care (auto-feed)".to_owned(),
                checked: self.snap.self_care,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ToggleSelfCare);
                }),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Auto-Work".to_owned(),
                checked: self.snap.auto_work,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ToggleAutoWork);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quick Snack".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::FeedSnack);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Quick Drink".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::GiveWater);
                }),
                ..Default::default()
            }
            .into(),
        ];

        // Food Store section
        let build_food_submenu =
            |cat_name: &str, foods: &[TrayFoodItem], money: f64| -> ksni::MenuItem<Self> {
                let sub_items: Vec<ksni::MenuItem<Self>> = foods
                    .iter()
                    .map(|f| {
                        let owned_name = f.name.clone();
                        let affordable = money >= f.price;
                        let label = format!("{} (${:.2})", f.name, f.price);
                        StandardItem {
                            label,
                            enabled: affordable,
                            activate: Box::new(move |this: &mut Self| {
                                let _ = this.tx.send(TrayCommand::BuyItem(owned_name.clone()));
                            }),
                            ..Default::default()
                        }
                        .into()
                    })
                    .collect();

                SubMenu {
                    label: format!("{cat_name} ({})", foods.len()),
                    submenu: sub_items,
                    ..Default::default()
                }
                .into()
            };

        let mut store_submenus = Vec::new();
        for (label, foods) in [
            ("Meals", &self.snap.meals),
            ("Snacks", &self.snap.snacks),
            ("Drinks", &self.snap.drinks),
            ("Functional", &self.snap.functional),
            ("Medicine", &self.snap.drugs),
            ("Gifts", &self.snap.gifts),
        ] {
            if !foods.is_empty() {
                store_submenus.push(build_food_submenu(label, foods, self.snap.pet_money));
            }
        }

        if !store_submenus.is_empty() {
            items.push(
                SubMenu {
                    label: format!("Store: buy (${:.2})", self.snap.pet_money),
                    submenu: store_submenus,
                    ..Default::default()
                }
                .into(),
            );
        }

        // Backpack (Inventory) section
        let mut bag_items: Vec<ksni::MenuItem<Self>> = self
            .snap
            .backpack
            .iter()
            .map(|item| {
                let owned_name = item.name.clone();
                let label = format!("{} (x{})", item.name, item.count);
                StandardItem {
                    label,
                    activate: Box::new(move |this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::FeedItem(owned_name.clone()));
                    }),
                    ..Default::default()
                }
                .into()
            })
            .collect();

        if bag_items.is_empty() {
            bag_items.push(
                StandardItem {
                    label: "(Empty)".to_owned(),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(
            SubMenu {
                label: format!("Backpack ({})", self.snap.backpack.len()),
                submenu: bag_items,
                ..Default::default()
            }
            .into(),
        );

        items.push(
            StandardItem {
                label: "Dance".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::Dance);
                }),
                ..Default::default()
            }
            .into(),
        );

        // Work / Study / Play section
        if let Some((work_name, rem_mins)) = &self.snap.active_work {
            items.push(MenuItem::Separator);
            items.push(
                StandardItem {
                    label: format!("{work_name} ({rem_mins} min left)"),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
            );
            items.push(
                StandardItem {
                    label: "Stop".to_owned(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::CancelWork);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        } else if !self.snap.available_works.is_empty() {
            let cur_lv = self.snap.pet_level;
            let sub_items: Vec<ksni::MenuItem<Self>> = self
                .snap
                .available_works
                .iter()
                .map(|(name, req_lv)| {
                    let owned_name = name.clone();
                    let unlocked = cur_lv >= *req_lv;
                    let label = if unlocked {
                        name.clone()
                    } else {
                        format!("{name} (Requires Lv.{req_lv})")
                    };
                    StandardItem {
                        label,
                        enabled: unlocked,
                        activate: Box::new(move |this: &mut Self| {
                            let _ = this.tx.send(TrayCommand::StartWork(owned_name.clone()));
                        }),
                        ..Default::default()
                    }
                    .into()
                })
                .collect();

            items.push(
                SubMenu {
                    label: "Work / Study / Play".to_owned(),
                    submenu: sub_items,
                    ..Default::default()
                }
                .into(),
            );
        }

        if self.snap.ai_enabled {
            items.push(
                StandardItem {
                    label: "Chat...".to_owned(),
                    activate: Box::new(|this: &mut Self| {
                        let _ = this.tx.send(TrayCommand::PromptAiChat);
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }

        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Reload Config".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::ReloadConfig);
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            StandardItem {
                label: "Quit".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.tx.send(TrayCommand::Quit);
                }),
                ..Default::default()
            }
            .into(),
        );

        items
    }
}

pub struct TrayController {
    handle: Option<Handle<VPetTray>>,
}

impl TrayController {
    #[must_use]
    pub fn spawn(initial: TraySnapshot, tx: Sender<TrayCommand>, face: Option<&Path>) -> Self {
        let icon_argb = argb_icon(face);
        let tray = VPetTray {
            snap: initial,
            tx,
            icon_argb,
        };
        let handle = match tray.assume_sni_available(true).spawn() {
            Ok(h) => Some(h),
            Err(err) => {
                warn!(%err, "StatusNotifierItem tray unavailable; continuing without tray");
                None
            }
        };
        Self { handle }
    }

    pub fn sync(&self, next: TraySnapshot) {
        if let Some(h) = &self.handle {
            let _ = h.update(move |tray| {
                tray.snap = next;
            });
        }
    }

    pub fn shutdown(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.shutdown();
        }
    }
}

/// The pet's face, cut from an idle `frame`, as the 64x64 tray icon.
fn face_pixmap(frame: &Path) -> Option<Pixmap> {
    let full = load_icon(frame, 1000)?;
    let (width, height) = (full.width() as f32, full.height() as f32);
    let mut face = Pixmap::new(ICON_SIZE, ICON_SIZE)?;
    // The head of a standing pet, as fractions of the frame.
    let scale = ICON_SIZE as f32 / (width * 0.42);
    face.draw_pixmap(
        0,
        0,
        full.as_ref(),
        &PixmapPaint {
            quality: FilterQuality::Bicubic,
            ..PixmapPaint::default()
        },
        Transform::from_row(
            scale,
            0.0,
            0.0,
            scale,
            -0.29 * width * scale,
            -0.05 * height * scale,
        ),
        None,
    );
    Some(face)
}

fn argb_icon(frame: Option<&Path>) -> Vec<u8> {
    let Some(pm) = frame
        .and_then(face_pixmap)
        .or_else(|| procedural_mascot_pixmap(ICON_SIZE).ok())
    else {
        return vec![0_u8; (ICON_SIZE * ICON_SIZE * 4) as usize];
    };
    let mut out = Vec::with_capacity(pm.data().len());
    for pixel in pm.pixels() {
        // Network byte order ARGB32 expected by StatusNotifierItem.
        let c = pixel.demultiply();
        out.extend_from_slice(&[c.alpha(), c.red(), c.green(), c.blue()]);
    }
    out
}
