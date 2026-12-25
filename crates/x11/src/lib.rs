//! X11 pet window for sessions without `wlr-layer-shell`: plain X11 desktops, and
//! compositors such as GNOME/Mutter through XWayland.
//!
//! The pet is an override-redirect window, so window managers never move, focus, or tile it.
//! It follows the pet around instead of covering the whole output like the layer surface does.

mod frame;
pub mod shell;

pub use shell::{X11Error, X11Shell};
