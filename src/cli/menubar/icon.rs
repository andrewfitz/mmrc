//! The menu bar icon, drawn in code: a template image (black, its alpha the shape), one per
//! [`Glyph`]. Two meshed gears: this machine the large one in front (bottom left), the rest
//! of the farm the small one behind (top right). A gear is solid while its machines compile
//! and an outline while they are idle; this machine's is filled halfway up while at most half
//! of its cores compile. A badge in the bottom-right corner marks a problem (a
//! disc with a `!` cut out), units waiting for a chosen machine (a ring), an upgrade (a dot)
//! or a placement rule in force (an arrowhead), cut out of what lies under it. With the
//! daemon down both gears are faint and crossed out.

use super::model::{Badge, Glyph, Load};

/// The icon's width and height in pixels (shown at 18 points, so sharp at 2x).
pub const SIZE: u32 = 36;

/// Samples per pixel along each axis, for anti-aliased edges.
const SUB: u32 = 4;

/// The outlines' stroke width, in pixels.
const STROKE: f32 = 3.0;

/// The clear space cut around a shape in front of another, in pixels.
const GAP: f32 = 2.5;

/// A gear: its center, the radius at the foot and at the tip of its teeth, its number of
/// teeth, the angle of its first tooth's middle (radians, y down) and its axle hole's radius
/// (0 for none).
struct Gear {
    center: (f32, f32),
    root: f32,
    tip: f32,
    teeth: f32,
    phase: f32,
    hole: f32,
}

/// This machine's gear (front) and the farm's (back), meshed: the front one's tooth points
/// where the back one's gap is.
const FRONT: Gear = Gear {
    center: (13.5, 22.5),
    root: 8.0,
    tip: 11.0,
    teeth: 8.0,
    phase: 0.0,
    hole: 3.5,
};
const BACK: Gear = Gear {
    center: (25.0, 11.0),
    root: 6.0,
    tip: 8.5,
    teeth: 6.0,
    phase: std::f32::consts::FRAC_PI_4,
    hole: 0.0,
};

/// The share of a tooth's period its flat top takes on each side of its middle, and the
/// share its flank takes.
const TOOTH_TOP: f32 = 0.2;
const TOOTH_FLANK: f32 = 0.1;

/// The badge's center, and its radius for a problem and for an upgrade.
const BADGE: (f32, f32) = (28.0, 28.0);
const PROBLEM_R: f32 = 7.0;
const UPGRADE_R: f32 = 4.5;
/// The waiting ring's middle radius and half width.
const RING_R: f32 = 5.4;
const RING_HALF: f32 = 1.6;
/// The rule's arrowhead: its corners.
const ARROW: [(f32, f32); 3] = [(23.5, 21.5), (23.5, 34.5), (34.0, 28.0)];

/// The alpha of the down icon's gears, of 1.
const FAINT: f32 = 0.45;

/// Signed radial distance from `(x, y)` to gear `g`'s edge (negative inside its body, outside
/// its axle hole).
fn gear(x: f32, y: f32, g: &Gear) -> f32 {
    let (dx, dy) = (x - g.center.0, y - g.center.1);
    let r = (dx * dx + dy * dy).sqrt();
    let t = ((dy.atan2(dx) - g.phase) * g.teeth / std::f32::consts::TAU + 0.5).rem_euclid(1.0);
    let flank = (((t - 0.5).abs() - TOOTH_TOP).max(0.0) / TOOTH_FLANK).min(1.0);
    let d = r - (g.root + (g.tip - g.root) * (1.0 - flank));
    if g.hole > 0.0 { d.max(g.hole - r) } else { d }
}

/// Distance from `(x, y)` to the segment from `a` to `b`.
fn segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = (((x - a.0) * dx + (y - a.1) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((x - a.0 - t * dx).powi(2) + (y - a.1 - t * dy).powi(2)).sqrt()
}

/// Whether `(x, y)` is in the `!` cut out of the problem badge.
fn bang(x: f32, y: f32) -> bool {
    let (cx, cy) = BADGE;
    segment(x, y, (cx, cy - 3.8), (cx, cy + 0.4)) <= 1.45
        || ((x - cx).powi(2) + (y - (cy + 3.8)).powi(2)).sqrt() <= 1.55
}

/// Signed distance from `(x, y)` to the rule's arrowhead (negative inside), as the largest
/// distance past any of its sides.
fn arrow(x: f32, y: f32) -> f32 {
    let mut d = f32::MIN;
    for i in 0..3 {
        let (a, b) = (ARROW[i], ARROW[(i + 1) % 3]);
        let (dx, dy) = (b.0 - a.0, b.1 - a.1);
        let len = (dx * dx + dy * dy).sqrt();
        // The outward normal of a clockwise side, in pixels with y down.
        let (nx, ny) = (-dy / len, dx / len);
        d = d.max((x - a.0) * nx + (y - a.1) * ny);
    }
    d
}

/// The badge's ink at `(x, y)`: `Some(1.0)` or `Some(0.0)` in the badge or the clear space
/// around it, `None` outside both.
fn badge_ink(badge: Badge, x: f32, y: f32) -> Option<f32> {
    let d = ((x - BADGE.0).powi(2) + (y - BADGE.1).powi(2)).sqrt();
    let (inside, outer) = match badge {
        Badge::None => return None,
        Badge::Problem => (d <= PROBLEM_R && !bang(x, y), d - PROBLEM_R),
        Badge::Upgrade => (d <= UPGRADE_R, d - UPGRADE_R),
        Badge::Waiting => ((d - RING_R).abs() <= RING_HALF, d - RING_R - RING_HALF),
        Badge::Rule => {
            let a = arrow(x, y);
            (a <= 0.0, a)
        }
    };
    if inside {
        Some(1.0)
    } else if outer <= GAP {
        Some(0.0)
    } else {
        None
    }
}

/// The gears: front and back, each solid or outlined, the back one cut clear of the front
/// one. Ink of 1 or 0.
fn gears(x: f32, y: f32, here: Load, farm: bool) -> f32 {
    let f = gear(x, y, &FRONT);
    let edge = if here == Load::Full {
        0.0
    } else {
        STROKE / 2.0
    };
    let filled = match here {
        Load::Idle => false,
        Load::Some => y >= FRONT.center.1,
        Load::Full => true,
    };
    if f.abs() <= edge || (filled && f <= 0.0) {
        return 1.0;
    }
    if f <= edge + GAP {
        return 0.0;
    }
    let b = gear(x, y, &BACK);
    if (farm && b <= 0.0) || (!farm && b.abs() <= STROKE / 2.0) {
        return 1.0;
    }
    0.0
}

/// The ink, 0 to 1, at the point `(x, y)` (pixels, origin top left) of `glyph`.
fn ink(glyph: Glyph, x: f32, y: f32) -> f32 {
    match glyph {
        Glyph::Down => {
            let d = segment(x, y, (4.0, 32.0), (32.0, 4.0));
            if d <= STROKE / 2.0 {
                1.0
            } else if d <= STROKE / 2.0 + GAP {
                0.0
            } else {
                gears(x, y, Load::Idle, false) * FAINT
            }
        }
        Glyph::Up { here, farm, badge } => {
            badge_ink(badge, x, y).unwrap_or_else(|| gears(x, y, here, farm))
        }
    }
}

/// The icon for `glyph`: [`SIZE`] by [`SIZE`] RGBA pixels, row by row, black with the shape
/// in its alpha.
pub fn rgba(glyph: Glyph) -> Vec<u8> {
    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut sum = 0.0;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SUB as f32;
                    sum += ink(glyph, x, y);
                }
            }
            let cover = sum / (SUB * SUB) as f32;
            out.extend_from_slice(&[0, 0, 0, (cover * 255.0).round() as u8]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alpha(img: &[u8], x: u32, y: u32) -> u8 {
        img[((y * SIZE + x) * 4 + 3) as usize]
    }

    fn up(here: Load, farm: bool, badge: Badge) -> Vec<u8> {
        rgba(Glyph::Up { here, farm, badge })
    }

    /// Each glyph has its own icon, every one a template image (black, shape in alpha) of
    /// the size the status item shows, with a clear margin.
    #[test]
    fn one_template_icon_per_glyph() {
        let all = Glyph::all();
        assert_eq!(all.len(), 31);
        let icons: Vec<Vec<u8>> = all.iter().map(|g| rgba(*g)).collect();
        for (g, img) in all.iter().zip(&icons) {
            assert_eq!(img.len(), (SIZE * SIZE * 4) as usize, "{g:?}");
            assert!(
                img.chunks(4).all(|p| p[..3] == [0, 0, 0]),
                "{g:?} is not black"
            );
            let drawn = img.chunks(4).filter(|p| p[3] > 0).count();
            assert!(drawn > 150, "{g:?}: {drawn} pixels drawn");
            for i in 0..SIZE {
                for (x, y) in [(i, 0), (i, SIZE - 1), (0, i), (SIZE - 1, i)] {
                    assert_eq!(alpha(img, x, y), 0, "{g:?} at {x},{y}");
                }
            }
        }
        for i in 0..icons.len() {
            for j in i + 1..icons.len() {
                assert_ne!(icons[i], icons[j], "{:?} and {:?}", all[i], all[j]);
            }
        }
    }

    /// The front gear is solid while this machine compiles, the back one while the farm does;
    /// the back one never shows through the front one.
    #[test]
    fn fill_shows_who_compiles() {
        let (fx, fy) = (FRONT.center.0 as u32 + 6, FRONT.center.1 as u32);
        let (bx, by) = (BACK.center.0 as u32 + 1, BACK.center.1 as u32);
        let idle = up(Load::Idle, false, Badge::None);
        assert_eq!(
            alpha(&idle, fx, fy),
            0,
            "idle: the front gear is an outline"
        );
        assert_eq!(alpha(&idle, bx, by), 0, "idle: the back gear is an outline");
        let here = up(Load::Full, false, Badge::None);
        assert_eq!(alpha(&here, fx, fy), 255);
        assert_eq!(alpha(&here, bx, by), 0);
        let farm = up(Load::Idle, true, Badge::None);
        assert_eq!(alpha(&farm, fx, fy), 0);
        assert_eq!(alpha(&farm, bx, by), 255);
        let some = up(Load::Some, false, Badge::None);
        let (sx, sy) = (FRONT.center.0 as u32, 6);
        assert_eq!(alpha(&some, sx, fy + sy), 255, "filled halfway up");
        assert_eq!(alpha(&some, sx, fy - sy), 0, "and an outline above");
        let both = up(Load::Full, true, Badge::None);
        assert_eq!(alpha(&both, fx, fy), 255);
        assert_eq!(alpha(&both, bx, by), 255);
        // The front gear's axle hole stays open.
        let (hx, hy) = (FRONT.center.0 as u32, FRONT.center.1 as u32);
        assert_eq!(alpha(&both, hx, hy), 0);
        // Just outside the front gear's tips: the gap, not the back gear.
        let gap = (FRONT.center.0 + FRONT.tip + 1.0) as u32;
        assert_eq!(alpha(&both, gap, FRONT.center.1 as u32), 0);
    }

    /// A problem badge has a `!` cut out of a disc; an upgrade badge is a smaller dot; either
    /// is cut clear of the gears under it.
    #[test]
    fn badges_mark_attention() {
        let (cx, cy) = (BADGE.0 as u32, BADGE.1 as u32);
        let p = up(Load::Full, true, Badge::Problem);
        assert_eq!(alpha(&p, cx, cy - 2), 0, "the `!` is cut out");
        assert_eq!(alpha(&p, cx - 5, cy), 255, "the disc around it");
        assert_eq!(alpha(&p, cx, cy + 3), 0, "the dot of the `!`");
        let u = up(Load::Full, true, Badge::Upgrade);
        assert_eq!(alpha(&u, cx, cy), 255, "the dot");
        assert_eq!(alpha(&u, cx - 6, cy), 0, "the clear ring");
        let w = up(Load::Full, true, Badge::Waiting);
        assert_eq!(alpha(&w, cx, cy), 0, "the ring's hole");
        assert_eq!(alpha(&w, cx - 5, cy), 255, "the ring");
        let r = up(Load::Full, true, Badge::Rule);
        assert_eq!(alpha(&r, cx, cy), 255, "the arrowhead");
        assert_eq!(alpha(&r, cx + 6, cy - 6), 0, "clear past its slanted side");
        assert_eq!(alpha(&r, 21, cy), 0, "clear left of it");
    }

    /// Down: faint gears crossed out by a solid stroke.
    #[test]
    fn down_is_faint_and_crossed_out() {
        let d = rgba(Glyph::Down);
        let c = SIZE / 2;
        assert_eq!(alpha(&d, c, c), 255, "the stroke");
        // The tip of the front gear's tooth pointing down and right, away from the stroke.
        let at = FRONT.center.0 + FRONT.tip / std::f32::consts::SQRT_2;
        let faint = alpha(&d, at as u32, (at + FRONT.center.1 - FRONT.center.0) as u32);
        assert!((100..=120).contains(&faint), "{faint}");
    }
}
