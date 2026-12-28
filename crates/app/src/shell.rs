//! Display backend selection: `wlr-layer-shell` where available, X11/XWayland elsewhere.

use std::ffi::OsStr;

use anyhow::{Result, anyhow, bail};
use calloop::LoopHandle;
use tracing::info;
use vpet_render::Pixmap;
use vpet_wayland::{LayerMode, SurfaceConfig, SurfaceEvent, WaylandShell};
use vpet_x11::X11Shell;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Wayland,
    X11,
}

impl Backend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Wayland => "wayland",
            Self::X11 => "x11",
        }
    }

    /// Parse a `display.backend` value into the backends to try, in order.
    pub fn candidates(raw: &str) -> Result<Vec<Self>> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "wayland" => Ok(vec![Self::Wayland]),
            "x11" => Ok(vec![Self::X11]),
            "" | "auto" => {
                let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
                Ok(auto_order(
                    set("WAYLAND_DISPLAY").is_some(),
                    set("DISPLAY").is_some(),
                    set("XDG_SESSION_TYPE").as_deref(),
                )
                .to_vec())
            }
            other => bail!("display backend must be `auto`, `wayland`, or `x11` (got `{other}`)"),
        }
    }
}

/// Wayland first, except in a plain X11 session: there, probing `$XDG_RUNTIME_DIR` for Wayland
/// sockets could find another session's compositor.
fn auto_order(wayland: bool, x11: bool, session_type: Option<&OsStr>) -> [Backend; 2] {
    if x11 && !wayland && session_type != Some(OsStr::new("wayland")) {
        [Backend::X11, Backend::Wayland]
    } else {
        [Backend::Wayland, Backend::X11]
    }
}

pub enum DesktopShell {
    Wayland(Box<WaylandShell>),
    X11(Box<X11Shell>),
}

macro_rules! delegate {
    ($($(#[$meta:meta])* fn $name:ident(&self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?;)*) => {
        $($(#[$meta])* pub fn $name(&self $(, $arg: $ty)*) $(-> $ret)? {
            match self {
                Self::Wayland(s) => s.$name($($arg),*),
                Self::X11(s) => s.$name($($arg),*),
            }
        })*
    };
}

macro_rules! delegate_mut {
    ($(fn $name:ident(&mut self $(, $arg:ident: $ty:ty)*) $(-> $ret:ty)?;)*) => {
        $(pub fn $name(&mut self $(, $arg: $ty)*) $(-> $ret)? {
            match self {
                Self::Wayland(s) => s.$name($($arg),*),
                Self::X11(s) => s.$name($($arg),*),
            }
        })*
    };
}

impl DesktopShell {
    /// Connect to the first working backend in `candidates`.
    pub fn connect_and_insert<D: 'static>(
        candidates: &[Backend],
        config: &SurfaceConfig,
        initial_sprite: &Pixmap,
        loop_handle: &LoopHandle<'_, D>,
        map_shell: fn(&mut D) -> &mut Self,
    ) -> Result<Self> {
        let mut failures = Vec::new();
        for backend in candidates {
            let (config, sprite) = (config.clone(), initial_sprite.clone());
            let result = match backend {
                Backend::Wayland => {
                    WaylandShell::connect_and_insert(config, sprite, loop_handle, move |d| {
                        match map_shell(d) {
                            Self::Wayland(s) => s,
                            Self::X11(_) => unreachable!("Wayland source runs only on Wayland"),
                        }
                    })
                    .map(|s| Self::Wayland(Box::new(s)))
                    .map_err(|e| e.to_string())
                }
                Backend::X11 => {
                    X11Shell::connect_and_insert(config, sprite, loop_handle, move |d| {
                        match map_shell(d) {
                            Self::X11(s) => s,
                            Self::Wayland(_) => unreachable!("X11 source runs only on X11"),
                        }
                    })
                    .map(|s| Self::X11(Box::new(s)))
                    .map_err(|e| e.to_string())
                }
            };
            match result {
                Ok(shell) => return Ok(shell),
                Err(err) => {
                    info!(backend = backend.as_str(), %err, "display backend unavailable");
                    failures.push(format!("{}: {err}", backend.as_str()));
                }
            }
        }
        Err(anyhow!(
            "no usable display backend ({})",
            failures.join("; ")
        ))
    }

    #[must_use]
    pub const fn backend(&self) -> Backend {
        match self {
            Self::Wayland(_) => Backend::Wayland,
            Self::X11(_) => Backend::X11,
        }
    }

    pub fn select_output(&mut self, preferred: Option<String>) -> Result<()> {
        match self {
            Self::Wayland(s) => s.select_output(preferred)?,
            Self::X11(s) => s.select_output(preferred)?,
        }
        Ok(())
    }

    delegate! {
        fn is_closed(&self) -> bool;
        fn active_output_name(&self) -> &str;
        fn output_logical_size(&self) -> (u32, u32);
        fn position(&self) -> (i32, i32);
        fn is_dragging(&self) -> bool;
        fn click_through(&self) -> bool;
        fn visible(&self) -> bool;
        fn layer_mode(&self) -> LayerMode;
        fn sprite_logical_size(&self) -> (u32, u32);
        fn user_idle(&self) -> Option<bool>;
    }

    delegate_mut! {
        fn set_sprite(&mut self, pixmap: Pixmap);
        fn set_bubble(&mut self, bubble: Option<Pixmap>);
        fn set_overlay_popup(&mut self, popup: Option<(Pixmap, (i32, i32))>);
        fn set_capture_input(&mut self, capture: bool);
        fn set_position(&mut self, x: i32, y: i32);
        fn set_click_through(&mut self, enabled: bool);
        fn toggle_click_through(&mut self) -> bool;
        fn set_visible(&mut self, visible: bool);
        fn set_layer_mode(&mut self, mode: LayerMode);
        fn present(&mut self);
        fn drain_events(&mut self) -> Vec<SurfaceEvent>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_prefers_wayland_except_in_plain_x11_sessions() {
        let wayland_first = [Backend::Wayland, Backend::X11];
        let x11_first = [Backend::X11, Backend::Wayland];
        let session = |s: &'static str| Some(OsStr::new(s));
        assert_eq!(auto_order(true, true, session("wayland")), wayland_first);
        assert_eq!(auto_order(false, true, session("x11")), x11_first);
        assert_eq!(auto_order(false, true, None), x11_first);
        assert_eq!(auto_order(false, true, session("wayland")), wayland_first);
        assert_eq!(auto_order(false, false, None), wayland_first);
    }

    #[test]
    fn explicit_backend_disables_fallback() {
        assert_eq!(Backend::candidates("X11").unwrap(), [Backend::X11]);
        assert_eq!(Backend::candidates("wayland").unwrap(), [Backend::Wayland]);
        assert_eq!(Backend::candidates("auto").unwrap().len(), 2);
        assert!(Backend::candidates("mir").is_err());
    }
}
