//! Drives the pet window on a real X server. Needs `$DISPLAY`, so it is ignored by default:
//! `xvfb-run cargo test -p vpet-x11 -- --ignored`

use std::time::{Duration, Instant};

use calloop::EventLoop;
use vpet_render::Pixmap;
use vpet_wayland::{BTN_LEFT, SurfaceConfig, SurfaceEvent};
use vpet_x11::X11Shell;
use x11rb::{
    connection::Connection,
    protocol::{
        shape::{self, ConnectionExt as _},
        xproto::{BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, Window},
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
};

struct App {
    shell: Option<X11Shell>,
    events: Vec<SurfaceEvent>,
}

impl App {
    fn run(&mut self, event_loop: &mut EventLoop<'_, Self>, millis: u64) {
        let end = Instant::now() + Duration::from_millis(millis);
        while Instant::now() < end {
            event_loop
                .dispatch(Some(Duration::from_millis(10)), self)
                .unwrap();
            let shell = self.shell.as_mut().unwrap();
            shell.present();
            self.events.extend(shell.drain_events());
        }
    }

    fn clicked(&mut self) -> bool {
        self.events.drain(..).any(
            |event| matches!(event, SurfaceEvent::Clicked { button, .. } if button == BTN_LEFT),
        )
    }
}

/// 100x100 with only the left half opaque.
fn half_opaque_sprite() -> Pixmap {
    let mut pixmap = Pixmap::new(100, 100).unwrap();
    for (i, px) in pixmap
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .enumerate()
    {
        if i % 100 < 50 {
            px.copy_from_slice(&[200, 40, 40, 255]);
        }
    }
    pixmap
}

fn find_pet_window(conn: &RustConnection, root: Window) -> Window {
    let children = conn.query_tree(root).unwrap().reply().unwrap().children;
    children
        .into_iter()
        .find(|&win| {
            conn.get_window_attributes(win)
                .unwrap()
                .reply()
                .is_ok_and(|attrs| attrs.override_redirect && attrs.map_state == 2.into())
        })
        .expect("mapped override-redirect pet window")
}

fn click(conn: &RustConnection, root: Window, x: i16, y: i16) {
    conn.warp_pointer(x11rb::NONE, root, 0, 0, 0, 0, x, y)
        .unwrap();
    for kind in [BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT] {
        conn.xtest_fake_input(kind, 1, 0, root, 0, 0, 0).unwrap();
    }
    // A round trip makes sure the server has processed the clicks.
    conn.get_input_focus().unwrap().reply().unwrap();
}

#[test]
#[ignore = "needs an X server; run with xvfb-run"]
fn pet_window_follows_the_pet_and_only_its_pixels_take_clicks() {
    let mut event_loop = EventLoop::<App>::try_new().unwrap();
    let shell = X11Shell::connect_and_insert(
        SurfaceConfig {
            initial_position: (40, 60),
            ..SurfaceConfig::default()
        },
        half_opaque_sprite(),
        &event_loop.handle(),
        |app: &mut App| app.shell.as_mut().unwrap(),
    )
    .unwrap();
    let mut app = App {
        shell: Some(shell),
        events: Vec::new(),
    };
    app.run(&mut event_loop, 300);

    let (conn, screen) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = find_pet_window(&conn, root);
    let origin = |conn: &RustConnection| {
        let pet = conn.shape_get_rectangles(window, shape::SK::INPUT).unwrap();
        let rect = pet.reply().unwrap().rectangles[0];
        let win = conn.get_geometry(window).unwrap().reply().unwrap();
        ((win.x + rect.x, win.y + rect.y), rect.width)
    };
    assert_eq!(origin(&conn), ((40, 60), 50));

    click(&conn, root, 60, 100);
    app.run(&mut event_loop, 200);
    assert!(app.clicked(), "the opaque half takes clicks");

    click(&conn, root, 120, 100);
    app.run(&mut event_loop, 200);
    assert!(!app.clicked(), "the transparent half lets clicks through");

    app.shell.as_mut().unwrap().set_position(300, 200);
    app.run(&mut event_loop, 200);
    assert_eq!(origin(&conn).0, (300, 200));

    app.shell.as_mut().unwrap().set_click_through(true);
    app.run(&mut event_loop, 200);
    click(&conn, root, 320, 240);
    app.run(&mut event_loop, 200);
    assert!(!app.clicked(), "click-through ignores every click");
}
