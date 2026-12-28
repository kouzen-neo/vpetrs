//! LPS parser, animation index, and content databases.

pub mod anim;
pub mod buff;
pub mod extras;
pub mod food;
pub mod lang;
pub mod lps;
pub mod scan;
pub mod season;
#[doc(hidden)]
pub mod testing;
pub mod text;
pub mod theme;

pub use anim::{
    AnimatType, AnimationEntry, AnimationIndex, AnimationSource, FoodKeyframe, FrameFile,
    GraphType, HitRect, MoveDef, PerMode, PetConfig, WorkDef, natural_cmp, natural_path_cmp,
    parse_frame_duration_ms,
};
pub use buff::BuffDatabase;
pub use extras::PhotoDef;
pub use food::{FoodDatabase, FoodItem};
pub use lang::{LangTable, clean_localized_text, contains_cjk};
pub use lps::{LpsDocument, LpsError, LpsLine, LpsSub, unescape_lps};
pub use scan::{ContentDatabase, ModMetadata};
pub use season::Holiday;
pub use text::{ClickTextEntry, LowTextEntry, NeedLevel, TextDatabase};
pub use theme::{ThemeDef, parse_hex_argb};
pub use vpet_core::{ModeType, WorkKind};
