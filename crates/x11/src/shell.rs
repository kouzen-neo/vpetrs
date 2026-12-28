//! Override-redirect X11 window mirroring the `WaylandShell` API.

use std::{
    os::fd::AsFd,
    time::{Duration, Instant},
};

use calloop::{Interest, LoopHandle, Mode, PostAction, generic::Generic};
use thiserror::Error;
use tracing::{info, warn};
use vpet_render::{Pixmap, compose_scene};
use vpet_wayland::{
    BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, LayerMode, MAX_INPUT_REGION_RECTS, PointerTracker, RectI32,
    SurfaceConfig, SurfaceEvent, alpha_mask_rects_scaled,
};
use x11rb::{
    COPY_DEPTH_FROM_PARENT, NONE,
    connection::{Connection, RequestConnection},
    errors::{ConnectError, ConnectionError, ReplyError, ReplyOrIdError},
    protocol::{
        Event,
        randr::{self, ConnectionExt as _},
        shape::{self, ConnectionExt as _},
        xproto::{
            Atom, AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc,
            ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask,
            GrabMode, ImageFormat, ImageOrder, PropMode, Rectangle, StackMode, VisualClass, Window,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

use crate::frame::{encode, intersect, silhouette, union};

/// Minimum delay between raises, so two always-on-top windows never fight in a busy loop.
const RAISE_INTERVAL: Duration = Duration::from_millis(250);
const COMPOSITOR_CHECK_INTERVAL: Duration = Duration::from_secs(2);
const PUT_IMAGE_HEADER_BYTES: usize = 32;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_ACTIVE_WINDOW,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
        _NET_WM_NAME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_UTILITY,
        _COMPTON_SHADOW,
        UTF8_STRING,
    }
}

#[derive(Debug, Error)]
pub enum X11Error {
    #[error("failed to connect to X11 display: {0}")]
    Connect(#[from] ConnectError),
    #[error("X11 connection failed: {0}")]
    Connection(#[from] ConnectionError),
    #[error("X11 request failed: {0}")]
    Reply(#[from] ReplyError),
    #[error("X11 request failed: {0}")]
    ReplyOrId(#[from] ReplyOrIdError),
    #[error("X server lacks the SHAPE extension")]
    NoShape,
    #[error("X server has no 32 bits-per-pixel TrueColor visual")]
    NoVisual,
    #[error("failed to insert X11 event source into calloop: {0}")]
    InsertSource(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Monitor {
    name: String,
    primary: bool,
    area: RectI32,
}

/// Space reserved around the sprite for bubbles. Only grows, so that a bubble appearing does
/// not resize the window (and flash) every time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Margins {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

pub struct X11Shell {
    conn: RustConnection,
    atoms: Atoms,
    compositor_atom: Atom,
    root: Window,
    window: Window,
    gc: u32,
    depth: u8,
    has_alpha: bool,
    msb_first: bool,
    has_monitors: bool,

    monitors: Vec<Monitor>,
    monitor: Monitor,
    config: SurfaceConfig,
    pointer_tracker: PointerTracker,

    sprite: Pixmap,
    bubble: Option<Pixmap>,
    overlay_popup: Option<(Pixmap, (i32, i32))>,
    capture_input: bool,
    pet_pos: (i32, i32),

    /// Composed sprite, bubble, and popup with its offset from the pet position.
    scene: Pixmap,
    scene_offset: (i32, i32),
    margins: Margins,
    geometry: RectI32,
    /// Window-relative rectangle holding pixels, or `None` when the window is blank.
    drawn: Option<RectI32>,
    needs_compose: bool,
    needs_redraw: bool,
    needs_region_update: bool,

    composited: bool,
    last_compositor_check: Instant,
    mapped: bool,
    pointer_grabbed: bool,
    active_window: Window,
    fullscreen_above: bool,
    needs_fullscreen_check: bool,
    needs_raise: bool,
    last_raise: Instant,
    closed: bool,

    pending_events: Vec<SurfaceEvent>,
}

impl X11Shell {
    /// Connect to `$DISPLAY`, create the pet window, and register the connection on `loop_handle`.
    pub fn connect_and_insert<D: 'static>(
        config: SurfaceConfig,
        initial_sprite: Pixmap,
        loop_handle: &LoopHandle<'_, D>,
        map_shell: impl Fn(&mut D) -> &mut X11Shell + 'static,
    ) -> Result<Self, X11Error> {
        let shell = Self::connect(config, initial_sprite)?;
        let fd = shell
            .conn
            .stream()
            .as_fd()
            .try_clone_to_owned()
            .map_err(|e| X11Error::InsertSource(e.to_string()))?;
        loop_handle
            .insert_source(
                Generic::new(fd, Interest::READ, Mode::Level),
                move |_, _, data| {
                    let shell = map_shell(data);
                    shell.present();
                    Ok(if shell.closed {
                        PostAction::Remove
                    } else {
                        PostAction::Continue
                    })
                },
            )
            .map_err(|e| X11Error::InsertSource(e.to_string()))?;
        Ok(shell)
    }

    fn connect(config: SurfaceConfig, sprite: Pixmap) -> Result<Self, X11Error> {
        let (conn, screen_num) = x11rb::connect(None)?;
        if conn
            .extension_information(shape::X11_EXTENSION_NAME)?
            .is_none()
        {
            return Err(X11Error::NoShape);
        }
        let has_monitors = conn
            .extension_information(randr::X11_EXTENSION_NAME)?
            .is_some()
            && {
                let v = conn.randr_query_version(1, 5)?.reply()?;
                (v.major_version, v.minor_version) >= (1, 5)
            };

        let atoms = Atoms::new(&conn)?.reply()?;
        let compositor_atom = conn
            .intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes())?
            .reply()?
            .atom;

        let setup = conn.setup();
        let msb_first = setup.image_byte_order == ImageOrder::MSB_FIRST;
        let screen = &setup.roots[screen_num];
        let root = screen.root;
        let is_32bpp = |depth: u8| {
            setup
                .pixmap_formats
                .iter()
                .any(|f| f.depth == depth && f.bits_per_pixel == 32)
        };
        let find_visual = |depth: u8| {
            screen
                .allowed_depths
                .iter()
                .filter(|d| d.depth == depth && is_32bpp(depth))
                .flat_map(|d| &d.visuals)
                .find(|v| v.class == VisualClass::TRUE_COLOR && v.red_mask == 0x00ff_0000)
                .map(|v| v.visual_id)
        };
        // Without an ARGB visual the pet still works as a shaped opaque window.
        let (depth, visual, has_alpha) = if let Some(v) = find_visual(32) {
            (32, v, true)
        } else {
            let v = find_visual(screen.root_depth).ok_or(X11Error::NoVisual)?;
            (screen.root_depth, v, false)
        };

        let colormap = conn.generate_id()?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual)?
            .check()?;
        let window = conn.generate_id()?;
        conn.create_window(
            depth,
            window,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            visual,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0)
                .border_pixel(0)
                .colormap(colormap)
                .event_mask(
                    EventMask::EXPOSURE
                        | EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::POINTER_MOTION
                        | EventMask::ENTER_WINDOW
                        | EventMask::LEAVE_WINDOW,
                ),
        )?
        .check()?;
        debug_assert_ne!(depth, COPY_DEPTH_FROM_PARENT);
        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?.check()?;

        let name = config.namespace.as_bytes();
        conn.change_property8(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_NAME,
            atoms.UTF8_STRING,
            name,
        )?;
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            name,
        )?;
        let class = [name, b"\0", name, b"\0"].concat();
        conn.change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            &class,
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._NET_WM_WINDOW_TYPE,
            AtomEnum::ATOM,
            &[atoms._NET_WM_WINDOW_TYPE_UTILITY],
        )?;
        // picom/compton would otherwise draw a drop shadow around the transparent window.
        conn.change_property32(
            PropMode::REPLACE,
            window,
            atoms._COMPTON_SHADOW,
            AtomEnum::CARDINAL,
            &[0],
        )?;

        // Track stacking changes and the focused window. This only sets our own event mask.
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE),
        )?
        .check()?;
        if has_monitors {
            conn.randr_select_input(root, randr::NotifyMask::SCREEN_CHANGE)?;
        }

        let now = Instant::now();
        let pet_pos = config.initial_position;
        let screen_area = RectI32 {
            x: 0,
            y: 0,
            w: i32::from(screen.width_in_pixels),
            h: i32::from(screen.height_in_pixels),
        };
        let mut shell = Self {
            atoms,
            compositor_atom,
            root,
            window,
            gc,
            depth,
            has_alpha,
            msb_first,
            has_monitors,
            monitors: Vec::new(),
            monitor: Monitor {
                name: "default".to_owned(),
                primary: true,
                area: screen_area,
            },
            config,
            pointer_tracker: PointerTracker::default(),
            scene: sprite.clone(),
            sprite,
            bubble: None,
            overlay_popup: None,
            capture_input: false,
            pet_pos,
            scene_offset: (0, 0),
            margins: Margins::default(),
            geometry: RectI32 {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
            drawn: None,
            needs_compose: true,
            needs_redraw: true,
            needs_region_update: true,
            composited: false,
            last_compositor_check: now,
            mapped: false,
            pointer_grabbed: false,
            active_window: NONE,
            fullscreen_above: false,
            needs_fullscreen_check: true,
            needs_raise: false,
            last_raise: now,
            closed: false,
            pending_events: Vec::new(),
            conn,
        };
        shell.composited = shell.detect_compositor()?;
        shell.refresh_monitors()?;
        shell.set_position(pet_pos.0, pet_pos.1);
        shell.try_present()?;
        info!(
            output = %shell.monitor.name,
            composited = shell.composited,
            "created X11 pet window"
        );
        Ok(shell)
    }

    pub const fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn active_output_name(&self) -> &str {
        &self.monitor.name
    }

    pub const fn output_logical_size(&self) -> (u32, u32) {
        (self.monitor.area.w as u32, self.monitor.area.h as u32)
    }

    pub const fn position(&self) -> (i32, i32) {
        self.pet_pos
    }

    pub const fn is_dragging(&self) -> bool {
        self.pointer_tracker.is_dragging()
    }

    pub const fn click_through(&self) -> bool {
        self.config.click_through
    }

    pub const fn visible(&self) -> bool {
        self.config.visible
    }

    pub const fn layer_mode(&self) -> LayerMode {
        self.config.layer
    }

    /// X11 has no per-window scale, so sprite pixels are screen pixels.
    pub fn sprite_logical_size(&self) -> (u32, u32) {
        (self.sprite.width(), self.sprite.height())
    }

    pub fn set_sprite(&mut self, pixmap: Pixmap) {
        if (pixmap.width(), pixmap.height()) != self.sprite_logical_size() {
            self.margins = Margins::default();
        }
        self.sprite = pixmap;
        self.needs_compose = true;
        self.needs_region_update = true;
    }

    pub fn set_bubble(&mut self, bubble: Option<Pixmap>) {
        self.needs_compose |= self.bubble.is_some() || bubble.is_some();
        self.bubble = bubble;
    }

    pub fn set_overlay_popup(&mut self, popup: Option<(Pixmap, (i32, i32))>) {
        self.needs_compose |= self.overlay_popup.is_some() || popup.is_some();
        self.overlay_popup = popup;
    }

    /// While enabled, the window spans the monitor so a click anywhere reaches the open menu.
    pub fn set_capture_input(&mut self, capture: bool) {
        if self.capture_input != capture {
            self.capture_input = capture;
            self.margins = Margins::default();
            self.needs_compose = true;
            self.needs_region_update = true;
        }
    }

    pub fn set_position(&mut self, x: i32, y: i32) {
        let (sw, sh) = (self.sprite.width() as i32, self.sprite.height() as i32);
        let (mw, mh) = (self.monitor.area.w, self.monitor.area.h);
        self.pet_pos = (x.clamp(-sw, mw), y.clamp(-sh, (mh - sh).max(0)));
    }

    /// Whether the user has not touched mouse or keyboard for a while; `None` without the
    /// MIT-SCREEN-SAVER extension (and on XWayland, which only sees X windows).
    #[must_use]
    pub fn user_idle(&self) -> Option<bool> {
        use x11rb::protocol::screensaver::ConnectionExt as _;
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return None;
        }
        let info = self
            .conn
            .screensaver_query_info(self.root)
            .ok()?
            .reply()
            .ok()?;
        Some(info.ms_since_user_input >= vpet_wayland::IDLE_AFTER_MS)
    }

    pub fn set_click_through(&mut self, enabled: bool) {
        if self.config.click_through != enabled {
            self.config.click_through = enabled;
            self.needs_region_update = true;
            info!(click_through = enabled, "updated click-through state");
        }
    }

    pub fn toggle_click_through(&mut self) -> bool {
        let next = !self.config.click_through;
        self.set_click_through(next);
        next
    }

    pub fn set_visible(&mut self, visible: bool) {
        if self.config.visible != visible {
            self.config.visible = visible;
            info!(visible, "updated surface visibility");
        }
    }

    pub fn set_layer_mode(&mut self, mode: LayerMode) {
        if self.config.layer != mode {
            self.config.layer = mode;
            self.needs_fullscreen_check = true;
            self.needs_raise = true;
            info!(layer = %mode.as_str(), "switched layer mode");
        }
    }

    pub fn select_output(&mut self, preferred: Option<String>) -> Result<(), X11Error> {
        if self.config.preferred_output != preferred {
            self.config.preferred_output = preferred;
            self.refresh_monitors()?;
        }
        Ok(())
    }

    pub fn drain_events(&mut self) -> Vec<SurfaceEvent> {
        std::mem::take(&mut self.pending_events)
    }

    /// Handle queued X11 events, then push pending window changes to the server.
    pub fn present(&mut self) {
        if self.closed {
            return;
        }
        if let Err(err) = self.try_present() {
            match err {
                // A request about someone else's window can fail harmlessly mid-destruction.
                X11Error::Reply(ReplyError::X11Error(e)) => warn!(?e, "X11 request rejected"),
                err => {
                    warn!(%err, "lost X11 connection");
                    self.closed = true;
                }
            }
        }
    }

    fn try_present(&mut self) -> Result<(), X11Error> {
        while let Some(event) = self.conn.poll_for_event()? {
            self.handle_event(&event)?;
        }
        if self.last_compositor_check.elapsed() >= COMPOSITOR_CHECK_INTERVAL {
            self.last_compositor_check = Instant::now();
            let composited = self.detect_compositor()?;
            if composited != self.composited {
                info!(composited, "compositor availability changed");
                self.composited = composited;
                self.needs_redraw = true;
            }
        }
        if self.needs_fullscreen_check {
            self.needs_fullscreen_check = false;
            self.fullscreen_above = self.config.layer == LayerMode::Top && self.fullscreen_active();
        }

        if !self.config.visible || self.fullscreen_above {
            if self.mapped {
                self.release_pointer()?;
                self.conn.unmap_window(self.window)?;
                self.mapped = false;
                self.drawn = None;
            }
            self.conn.flush()?;
            return Ok(());
        }

        self.compose();
        self.sync_geometry()?;
        self.sync_contents()?;
        self.sync_pointer_grab()?;
        self.sync_stacking()?;
        self.conn.flush()?;
        Ok(())
    }

    fn compose(&mut self) {
        if !self.needs_compose {
            return;
        }
        self.needs_compose = false;
        self.needs_redraw = true;
        let popup = self.overlay_popup.as_ref().map(|(pm, pos)| {
            let rel = (pos.0 - self.pet_pos.0, pos.1 - self.pet_pos.1);
            (pm, rel)
        });
        (self.scene, self.scene_offset) = compose_scene(&self.sprite, self.bubble.as_ref(), popup);

        if !self.capture_input {
            let (dx, dy) = self.scene_offset;
            let right = dx + self.scene.width() as i32 - self.sprite.width() as i32;
            let bottom = dy + self.scene.height() as i32 - self.sprite.height() as i32;
            let grown = Margins {
                left: self.margins.left.max(-dx),
                top: self.margins.top.max(-dy),
                right: self.margins.right.max(right),
                bottom: self.margins.bottom.max(bottom),
            };
            if grown != self.margins {
                self.margins = grown;
                self.needs_region_update = true;
            }
        }
    }

    /// Pet position relative to the window.
    const fn pet_in_window(&self) -> (i32, i32) {
        if self.capture_input {
            self.pet_pos
        } else {
            (self.margins.left, self.margins.top)
        }
    }

    /// Monitor area relative to the window. Pixels outside would leak onto the next monitor.
    const fn monitor_in_window(&self) -> RectI32 {
        RectI32 {
            x: self.monitor.area.x - self.geometry.x,
            y: self.monitor.area.y - self.geometry.y,
            w: self.monitor.area.w,
            h: self.monitor.area.h,
        }
    }

    fn sync_geometry(&mut self) -> Result<(), X11Error> {
        let area = self.monitor.area;
        let next = if self.capture_input {
            // One row short of the monitor: Mutter treats a monitor-sized override-redirect
            // window as a fullscreen app and would hide the panel.
            RectI32 {
                h: (area.h - 1).max(1),
                ..area
            }
        } else {
            let m = self.margins;
            RectI32 {
                x: area.x + self.pet_pos.0 - m.left,
                y: area.y + self.pet_pos.1 - m.top,
                w: self.sprite.width() as i32 + m.left + m.right,
                h: self.sprite.height() as i32 + m.top + m.bottom,
            }
        };
        if next == self.geometry {
            return Ok(());
        }
        if (next.w, next.h) != (self.geometry.w, self.geometry.h) {
            // The server clears a resized window to its transparent background.
            self.drawn = None;
            self.needs_redraw = true;
            self.needs_region_update = true;
        }
        self.geometry = next;
        self.conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(next.x)
                .y(next.y)
                .width(next.w as u32)
                .height(next.h as u32),
        )?;
        Ok(())
    }

    fn sync_contents(&mut self) -> Result<(), X11Error> {
        let pet = self.pet_in_window();
        let origin = (pet.0 + self.scene_offset.0, pet.1 + self.scene_offset.1);
        let window_area = RectI32 {
            x: 0,
            y: 0,
            w: self.geometry.w,
            h: self.geometry.h,
        };
        let visible = intersect(
            RectI32 {
                x: origin.0,
                y: origin.1,
                w: self.scene.width() as i32,
                h: self.scene.height() as i32,
            },
            window_area,
        )
        .and_then(|r| intersect(r, self.monitor_in_window()));

        if visible != self.drawn {
            self.needs_redraw = true;
            self.needs_region_update = true;
        }
        if self.needs_region_update {
            self.needs_region_update = false;
            self.apply_input_region(pet, window_area)?;
        }

        let blended = self.composited && self.has_alpha;
        if self.needs_redraw {
            if blended {
                self.conn.shape_mask(
                    shape::SO::SET,
                    shape::SK::BOUNDING,
                    self.window,
                    0,
                    0,
                    NONE,
                )?;
            } else {
                let rects = visible
                    .map(|v| silhouette(&self.scene, origin, v))
                    .unwrap_or_default();
                self.set_shape(shape::SK::BOUNDING, &rects)?;
            }
        }
        if !self.mapped {
            self.conn.map_window(self.window)?;
            self.mapped = true;
            self.needs_raise = true;
            self.needs_redraw = true;
            self.drawn = None;
        }
        if !self.needs_redraw {
            return Ok(());
        }
        self.needs_redraw = false;

        let damage = match (self.drawn, visible) {
            (Some(a), Some(b)) => union(a, b),
            (Some(r), None) | (None, Some(r)) => r,
            (None, None) => return Ok(()),
        };
        self.drawn = visible;
        let pixels = encode(
            &self.scene,
            origin,
            visible,
            damage,
            blended,
            self.msb_first,
        );
        self.put_pixels(damage, &pixels)
    }

    fn put_pixels(&self, area: RectI32, pixels: &[u8]) -> Result<(), X11Error> {
        let stride = area.w as usize * 4;
        let max = self
            .conn
            .maximum_request_bytes()
            .saturating_sub(PUT_IMAGE_HEADER_BYTES);
        let rows = (max / stride).max(1);
        for (i, chunk) in pixels.chunks(rows * stride).enumerate() {
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                area.w as u16,
                (chunk.len() / stride) as u16,
                area.x as i16,
                (area.y + (i * rows) as i32) as i16,
                0,
                self.depth,
                chunk,
            )?;
        }
        Ok(())
    }

    fn apply_input_region(&self, pet: (i32, i32), window_area: RectI32) -> Result<(), X11Error> {
        let rects = if self.capture_input {
            vec![window_area]
        } else if self.config.click_through {
            Vec::new()
        } else {
            let clip = self.monitor_in_window();
            alpha_mask_rects_scaled(
                self.sprite.data(),
                self.sprite_logical_size(),
                1,
                pet,
                16,
                MAX_INPUT_REGION_RECTS,
            )
            .into_iter()
            .filter_map(|r| intersect(r, clip))
            .collect()
        };
        self.set_shape(shape::SK::INPUT, &rects)
    }

    fn set_shape(&self, kind: shape::SK, rects: &[RectI32]) -> Result<(), X11Error> {
        let rects: Vec<Rectangle> = rects
            .iter()
            .map(|r| Rectangle {
                x: r.x as i16,
                y: r.y as i16,
                width: r.w as u16,
                height: r.h as u16,
            })
            .collect();
        self.conn.shape_rectangles(
            shape::SO::SET,
            kind,
            ClipOrdering::UNSORTED,
            self.window,
            0,
            0,
            &rects,
        )?;
        Ok(())
    }

    /// Without a compositor the window is cut to its silhouette and cannot catch outside
    /// clicks, so an open menu needs a pointer grab instead.
    fn sync_pointer_grab(&mut self) -> Result<(), X11Error> {
        let wanted = self.capture_input && !(self.composited && self.has_alpha);
        if wanted && !self.pointer_grabbed {
            // Failure is harmless: the menu still closes when clicked on or via the pet.
            self.conn
                .grab_pointer(
                    false,
                    self.window,
                    EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    NONE,
                    NONE,
                    x11rb::CURRENT_TIME,
                )?
                .discard_reply_and_errors();
            self.pointer_grabbed = true;
        } else if !wanted {
            self.release_pointer()?;
        }
        Ok(())
    }

    fn release_pointer(&mut self) -> Result<(), X11Error> {
        if self.pointer_grabbed {
            self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
            self.pointer_grabbed = false;
        }
        Ok(())
    }

    fn sync_stacking(&mut self) -> Result<(), X11Error> {
        if self.needs_raise && self.last_raise.elapsed() >= RAISE_INTERVAL {
            self.needs_raise = false;
            self.last_raise = Instant::now();
            self.conn.configure_window(
                self.window,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )?;
        }
        Ok(())
    }

    fn detect_compositor(&self) -> Result<bool, X11Error> {
        let owner = self.conn.get_selection_owner(self.compositor_atom)?;
        Ok(owner.reply()?.owner != NONE)
    }

    /// Whether the focused window is fullscreen on the pet's monitor.
    fn fullscreen_active(&mut self) -> bool {
        // Any failure means the window vanished, and with it the fullscreen state.
        self.query_fullscreen().unwrap_or(false)
    }

    fn query_fullscreen(&mut self) -> Result<bool, X11Error> {
        let active = self
            .conn
            .get_property(
                false,
                self.root,
                self.atoms._NET_ACTIVE_WINDOW,
                AtomEnum::WINDOW,
                0,
                1,
            )?
            .reply()?
            .value32()
            .and_then(|mut v| v.next())
            .unwrap_or(NONE);
        if active != self.active_window {
            self.active_window = active;
            if active != NONE && active != self.window {
                self.conn
                    .change_window_attributes(
                        active,
                        &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                    )?
                    .check()?;
            }
        }
        if active == NONE {
            return Ok(false);
        }
        let state = self
            .conn
            .get_property(
                false,
                active,
                self.atoms._NET_WM_STATE,
                AtomEnum::ATOM,
                0,
                64,
            )?
            .reply()?;
        let fullscreen = state
            .value32()
            .is_some_and(|mut v| v.any(|a| a == self.atoms._NET_WM_STATE_FULLSCREEN));
        if !fullscreen {
            return Ok(false);
        }
        let geo = self.conn.get_geometry(active)?.reply()?;
        let pos = self
            .conn
            .translate_coordinates(active, self.root, 0, 0)?
            .reply()?;
        let area = RectI32 {
            x: i32::from(pos.dst_x),
            y: i32::from(pos.dst_y),
            w: i32::from(geo.width),
            h: i32::from(geo.height),
        };
        Ok(intersect(area, self.monitor.area).is_some())
    }

    fn refresh_monitors(&mut self) -> Result<(), X11Error> {
        let mut monitors = Vec::new();
        if self.has_monitors {
            let reply = self.conn.randr_get_monitors(self.root, true)?.reply()?;
            for m in reply
                .monitors
                .iter()
                .filter(|m| m.width > 0 && m.height > 0)
            {
                let name = self.conn.get_atom_name(m.name)?.reply()?.name;
                monitors.push(Monitor {
                    name: String::from_utf8_lossy(&name).into_owned(),
                    primary: m.primary,
                    area: RectI32 {
                        x: i32::from(m.x),
                        y: i32::from(m.y),
                        w: i32::from(m.width),
                        h: i32::from(m.height),
                    },
                });
            }
        }
        if monitors.is_empty() {
            let geo = self.conn.get_geometry(self.root)?.reply()?;
            monitors.push(Monitor {
                name: "default".to_owned(),
                primary: true,
                area: RectI32 {
                    x: 0,
                    y: 0,
                    w: i32::from(geo.width),
                    h: i32::from(geo.height),
                },
            });
        }
        self.monitors = monitors;

        let next = pick_monitor(&self.monitors, self.config.preferred_output.as_deref()).clone();
        if next != self.monitor {
            info!(output = %next.name, area = ?next.area, "using X11 monitor");
            self.monitor = next;
            self.needs_redraw = true;
            self.needs_region_update = true;
            self.needs_fullscreen_check = true;
            self.set_position(self.pet_pos.0, self.pet_pos.1);
        }
        Ok(())
    }

    fn handle_event(&mut self, event: &Event) -> Result<(), X11Error> {
        match event {
            Event::ButtonPress(e) if e.event == self.window => {
                let pos = self.to_output(e.root_x, e.root_y);
                let button = match e.detail {
                    1 => BTN_LEFT,
                    2 => BTN_MIDDLE,
                    3 => BTN_RIGHT,
                    4 | 5 => {
                        self.pending_events.push(SurfaceEvent::Axis {
                            x: pos.0,
                            y: pos.1,
                            dy: if e.detail == 5 { 1.0 } else { -1.0 },
                        });
                        return Ok(());
                    }
                    _ => return Ok(()),
                };
                let ev = self.pointer_tracker.on_press(button, pos, self.pet_pos);
                self.pending_events.extend(ev);
            }
            Event::ButtonRelease(e) if e.event == self.window && e.detail == 1 => {
                let pos = self.to_output(e.root_x, e.root_y);
                let ev = self.pointer_tracker.on_release(BTN_LEFT, pos, self.pet_pos);
                self.pending_events.extend(ev);
            }
            Event::MotionNotify(e) if e.event == self.window => {
                let pos = self.to_output(e.root_x, e.root_y);
                let ev = self.pointer_tracker.on_motion(
                    pos,
                    self.output_logical_size(),
                    self.sprite_logical_size(),
                );
                if let Some(
                    SurfaceEvent::DragStarted { pet_x, pet_y }
                    | SurfaceEvent::Dragged { pet_x, pet_y },
                ) = ev
                {
                    self.set_position(pet_x, pet_y);
                }
                self.pending_events.extend(ev);
            }
            Event::EnterNotify(e) if e.event == self.window => {
                let pos = self.to_output(e.root_x, e.root_y);
                self.pending_events
                    .extend(self.pointer_tracker.on_enter(pos));
            }
            Event::LeaveNotify(e) if e.event == self.window => {
                self.pending_events.extend(self.pointer_tracker.on_leave());
            }
            Event::Expose(e) if e.window == self.window => {
                self.needs_redraw = true;
            }
            Event::ConfigureNotify(e) if e.window != self.window => self.needs_raise = true,
            Event::MapNotify(e) if e.window != self.window => self.needs_raise = true,
            Event::PropertyNotify(e)
                if e.atom == self.atoms._NET_ACTIVE_WINDOW
                    || e.atom == self.atoms._NET_WM_STATE =>
            {
                self.needs_fullscreen_check = true;
            }
            Event::Error(e) => warn!(?e, "X11 request rejected"),
            Event::RandrScreenChangeNotify(_) => self.refresh_monitors()?,
            _ => {}
        }
        Ok(())
    }

    /// Root coordinates to monitor-local ones, matching layer-shell surface coordinates.
    fn to_output(&self, root_x: i16, root_y: i16) -> (f64, f64) {
        (
            f64::from(i32::from(root_x) - self.monitor.area.x),
            f64::from(i32::from(root_y) - self.monitor.area.y),
        )
    }
}

/// Monitor called `preferred`, else the primary one, else the first.
fn pick_monitor<'a>(monitors: &'a [Monitor], preferred: Option<&str>) -> &'a Monitor {
    preferred
        .and_then(|name| monitors.iter().find(|m| m.name == name))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .unwrap_or(&monitors[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_selection_prefers_name_then_primary_then_first() {
        let mon = |name: &str, primary| Monitor {
            name: name.to_owned(),
            primary,
            area: RectI32 {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            },
        };
        let mons = [mon("HDMI-1", false), mon("eDP-1", true)];
        assert_eq!(pick_monitor(&mons, Some("HDMI-1")).name, "HDMI-1");
        assert_eq!(pick_monitor(&mons, Some("gone")).name, "eDP-1");
        assert_eq!(pick_monitor(&mons, None).name, "eDP-1");
        assert_eq!(pick_monitor(&mons[..1], None).name, "HDMI-1");
    }
}
