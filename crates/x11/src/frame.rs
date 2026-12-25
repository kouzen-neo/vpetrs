//! Pure pixel helpers: scene to X11 `ZPixmap` conversion and 1-bit silhouette extraction.

use vpet_render::Pixmap;
use vpet_wayland::RectI32;

/// Alpha at which a pixel counts as solid when no compositor can blend the window.
const OPAQUE_ALPHA: u8 = 128;

pub fn intersect(a: RectI32, b: RectI32) -> Option<RectI32> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    (x1 > x0 && y1 > y0).then_some(RectI32 {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    })
}

pub fn union(a: RectI32, b: RectI32) -> RectI32 {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    RectI32 {
        x: x0,
        y: y0,
        w: (a.x + a.w).max(b.x + b.w) - x0,
        h: (a.y + a.h).max(b.y + b.h) - y0,
    }
}

/// Render the part of `scene` (placed at `origin`) inside `visible` into a buffer covering
/// `damage`. Everything else in `damage` becomes transparent.
pub fn encode(
    scene: &Pixmap,
    origin: (i32, i32),
    visible: Option<RectI32>,
    damage: RectI32,
    blended: bool,
    msb_first: bool,
) -> Vec<u8> {
    let mut out = vec![0_u8; damage.w as usize * damage.h as usize * 4];
    let Some(area) = visible.and_then(|v| intersect(v, damage)) else {
        return out;
    };
    let src = scene.data();
    let stride = scene.width() as usize * 4;
    for y in area.y..area.y + area.h {
        let from = (y - origin.1) as usize * stride + (area.x - origin.0) as usize * 4;
        let to = ((y - damage.y) as usize * damage.w as usize + (area.x - damage.x) as usize) * 4;
        let len = area.w as usize * 4;
        for (s, d) in src[from..from + len]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out[to..to + len].as_chunks_mut::<4>().0)
        {
            let [mut r, mut g, mut b, a] = *s;
            if !blended && a != 0 {
                // Nothing blends the premultiplied color, so restore the solid one.
                let solid = |c: u8| (u16::from(c) * 255 / u16::from(a)).min(255) as u8;
                (r, g, b) = (solid(r), solid(g), solid(b));
            }
            *d = if msb_first {
                [a, r, g, b]
            } else {
                [b, g, r, a]
            };
        }
    }
    out
}

/// Pixel-exact silhouette of `scene` inside `visible`, merging identical consecutive rows.
pub fn silhouette(scene: &Pixmap, origin: (i32, i32), visible: RectI32) -> Vec<RectI32> {
    let src = scene.data();
    let width = scene.width() as usize;
    let mut out: Vec<RectI32> = Vec::new();
    let mut prev_row = 0..0;
    for y in visible.y..visible.y + visible.h {
        let row_start = out.len();
        let mut run: Option<i32> = None;
        for x in visible.x..=visible.x + visible.w {
            let solid = x < visible.x + visible.w && {
                let idx = (y - origin.1) as usize * width + (x - origin.0) as usize;
                src[idx * 4 + 3] >= OPAQUE_ALPHA
            };
            match (run, solid) {
                (None, true) => run = Some(x),
                (Some(start), false) => {
                    out.push(RectI32 {
                        x: start,
                        y,
                        w: x - start,
                        h: 1,
                    });
                    run = None;
                }
                _ => {}
            }
        }
        let row = row_start..out.len();
        let same = !row.is_empty()
            && row.len() == prev_row.len()
            && out[row.clone()]
                .iter()
                .zip(&out[prev_row.clone()])
                .all(|(a, b)| a.x == b.x && a.w == b.w);
        if same {
            out.truncate(row_start);
            for rect in &mut out[prev_row.clone()] {
                rect.h += 1;
            }
        } else {
            prev_row = row;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: i32, y: i32, w: i32, h: i32) -> RectI32 {
        RectI32 { x, y, w, h }
    }

    fn scene_2x2() -> Pixmap {
        let mut pm = Pixmap::new(2, 2).unwrap();
        // Premultiplied: opaque red, half-transparent green, transparent, opaque blue.
        pm.data_mut().copy_from_slice(&[
            255, 0, 0, 255, 0, 128, 0, 128, //
            0, 0, 0, 0, 0, 0, 255, 255,
        ]);
        pm
    }

    #[test]
    fn encode_places_scene_and_clears_the_rest_of_the_damage() {
        let scene = scene_2x2();
        let out = encode(
            &scene,
            (1, 0),
            Some(rect(1, 0, 2, 2)),
            rect(0, 0, 3, 2),
            true,
            false,
        );
        assert_eq!(&out[..12], &[0, 0, 0, 0, 0, 0, 255, 255, 0, 128, 0, 128]);
        assert_eq!(&out[12..], &[0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 0, 255]);
    }

    #[test]
    fn encode_restores_solid_colors_without_a_compositor() {
        let scene = scene_2x2();
        let all = rect(0, 0, 2, 2);
        let out = encode(&scene, (0, 0), Some(all), all, false, false);
        assert_eq!(&out[4..8], &[0, 255, 0, 128]);
        let msb = encode(&scene, (0, 0), Some(all), all, true, true);
        assert_eq!(&msb[..4], &[255, 255, 0, 0]);
    }

    #[test]
    fn encode_hides_pixels_outside_the_monitor() {
        let scene = scene_2x2();
        let all = rect(0, 0, 2, 2);
        let out = encode(&scene, (0, 0), Some(rect(0, 0, 1, 2)), all, true, false);
        assert_eq!(&out[4..8], &[0; 4]);
        assert_eq!(&out[12..], &[0; 4]);
        assert!(
            encode(&scene, (0, 0), None, all, true, false)
                .iter()
                .all(|b| *b == 0)
        );
    }

    #[test]
    fn silhouette_is_pixel_exact_and_merges_rows() {
        let scene = scene_2x2();
        assert_eq!(
            silhouette(&scene, (0, 0), rect(0, 0, 2, 2)),
            vec![rect(0, 0, 2, 1), rect(1, 1, 1, 1)]
        );
        let mut solid = Pixmap::new(3, 4).unwrap();
        solid.data_mut().fill(255);
        assert_eq!(
            silhouette(&solid, (5, 6), rect(5, 6, 3, 4)),
            vec![rect(5, 6, 3, 4)]
        );
    }
}
