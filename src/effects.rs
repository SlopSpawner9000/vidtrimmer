//! Visual effects applied to the whole export: covering boxes, blurred regions and a crop.
//! Everything is stored in source-video pixel coordinates.

use eframe::egui::{Pos2, Rect, Vec2};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RegionKind {
    /// solid rectangle, sRGB colour
    Box { color: [u8; 3] },
    /// gaussian blur, sigma in source pixels
    Blur { strength: f32 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Region {
    pub kind: RegionKind,
    pub rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Aspect {
    #[default]
    Free,
    R16x9,
    R9x16,
    R4x3,
    R1x1,
}

impl Aspect {
    pub const ALL: [Aspect; 5] = [Aspect::Free, Aspect::R16x9, Aspect::R9x16, Aspect::R4x3, Aspect::R1x1];

    pub fn label(self) -> &'static str {
        match self {
            Aspect::Free => "free",
            Aspect::R16x9 => "16:9",
            Aspect::R9x16 => "9:16",
            Aspect::R4x3 => "4:3",
            Aspect::R1x1 => "1:1",
        }
    }

    /// width / height
    pub fn ratio(self) -> Option<f32> {
        match self {
            Aspect::Free => None,
            Aspect::R16x9 => Some(16.0 / 9.0),
            Aspect::R9x16 => Some(9.0 / 16.0),
            Aspect::R4x3 => Some(4.0 / 3.0),
            Aspect::R1x1 => Some(1.0),
        }
    }
}

pub const DEFAULT_BOX_COLOR: [u8; 3] = [0, 0, 0];
pub const DEFAULT_BLUR: f32 = 25.0;
/// Regions smaller than this (source px) are discarded.
pub const MIN_SIZE: f32 = 8.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Effects {
    /// drawn in order; later regions cover earlier ones
    pub regions: Vec<Region>,
    pub crop: Option<Rect>,
    pub crop_aspect: Aspect,
}

impl Effects {
    pub fn is_empty(&self) -> bool {
        self.regions.is_empty() && self.crop.is_none()
    }

    /// Output frame size after cropping.
    pub fn output_size(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        match self.crop.map(|c| even_rect(c, src_w, src_h)) {
            Some((_, _, w, h)) => (w, h),
            None => (src_w, src_h),
        }
    }

    /// Filter chain taking `[input]` and producing `[output]`, or None when there's nothing to do.
    /// `with_crop = false` leaves the crop out (used for the live preview, where the crop is shown
    /// as dimming instead so the overlay coordinates stay put).
    pub fn graph(&self, input: &str, output: &str, src_w: u32, src_h: u32, with_crop: bool) -> Option<String> {
        let mut steps: Vec<String> = Vec::new();
        let mut n = 0;
        let mut cur = input.to_string();
        let next = |n: &mut usize| {
            *n += 1;
            format!("fx{n}")
        };
        for r in &self.regions {
            let (x, y, w, h) = even_rect(r.rect, src_w, src_h);
            if w < 2 || h < 2 {
                continue;
            }
            let out = next(&mut n);
            match r.kind {
                RegionKind::Box { color: [cr, cg, cb] } => {
                    steps.push(format!(
                        "[{cur}]drawbox=x={x}:y={y}:w={w}:h={h}:color=0x{cr:02X}{cg:02X}{cb:02X}@1:t=fill[{out}]"
                    ));
                }
                RegionKind::Blur { strength } => {
                    let (base, part, blurred) = (next(&mut n), next(&mut n), next(&mut n));
                    steps.push(format!(
                        "[{cur}]split=2[{base}][{part}];[{part}]crop={w}:{h}:{x}:{y},gblur=sigma={:.1}:steps=3[{blurred}];[{base}][{blurred}]overlay={x}:{y}[{out}]",
                        strength.max(1.0)
                    ));
                }
            }
            cur = out;
        }
        if with_crop && let Some(c) = self.crop {
            let (x, y, w, h) = even_rect(c, src_w, src_h);
            let out = next(&mut n);
            steps.push(format!("[{cur}]crop={w}:{h}:{x}:{y}[{out}]"));
            cur = out;
        }
        if steps.is_empty() {
            return None;
        }
        // rename the final label
        let last = steps.pop().unwrap();
        let last = last.strip_suffix(&format!("[{cur}]")).unwrap_or(&last).to_string() + &format!("[{output}]");
        steps.push(last);
        Some(steps.join(";"))
    }
}

/// Clamp to the frame and round to even values (yuv420 chroma is subsampled by 2).
pub fn even_rect(r: Rect, src_w: u32, src_h: u32) -> (u32, u32, u32, u32) {
    let ev = |v: f32| ((v / 2.0).round() as i64 * 2).max(0) as u32;
    let x0 = ev(r.min.x.clamp(0.0, src_w as f32)).min(src_w);
    let y0 = ev(r.min.y.clamp(0.0, src_h as f32)).min(src_h);
    let x1 = ev(r.max.x.clamp(0.0, src_w as f32)).min(src_w);
    let y1 = ev(r.max.y.clamp(0.0, src_h as f32)).min(src_h);
    (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
}

/// Where the video frame lands inside `area` (mpv keeps the aspect ratio and centres it).
pub fn video_rect(area: Rect, src_w: u32, src_h: u32) -> Rect {
    if src_w == 0 || src_h == 0 {
        return area;
    }
    let scale = (area.width() / src_w as f32).min(area.height() / src_h as f32);
    let size = Vec2::new(src_w as f32 * scale, src_h as f32 * scale);
    Rect::from_center_size(area.center(), size)
}

/// Maps between screen points and source pixels for a displayed video rect.
#[derive(Clone, Copy)]
pub struct Mapping {
    pub screen: Rect,
    pub src_w: f32,
    pub src_h: f32,
}

impl Mapping {
    pub fn to_src(self, p: Pos2) -> Pos2 {
        Pos2::new(
            ((p.x - self.screen.min.x) / self.screen.width() * self.src_w).clamp(0.0, self.src_w),
            ((p.y - self.screen.min.y) / self.screen.height() * self.src_h).clamp(0.0, self.src_h),
        )
    }

    pub fn to_screen(self, p: Pos2) -> Pos2 {
        Pos2::new(
            self.screen.min.x + p.x / self.src_w * self.screen.width(),
            self.screen.min.y + p.y / self.src_h * self.screen.height(),
        )
    }

    pub fn rect_to_screen(self, r: Rect) -> Rect {
        Rect::from_min_max(self.to_screen(r.min), self.to_screen(r.max))
    }

}

/// Keep `r` inside the frame without changing its size (for moving).
pub fn clamp_move(r: Rect, src_w: f32, src_h: f32) -> Rect {
    let size = r.size().min(Vec2::new(src_w, src_h));
    let x = r.min.x.clamp(0.0, src_w - size.x);
    let y = r.min.y.clamp(0.0, src_h - size.y);
    Rect::from_min_size(Pos2::new(x, y), size)
}

/// Rectangle from an anchor corner to a dragged point, optionally locked to an aspect ratio,
/// and kept inside the frame.
pub fn drag_rect(anchor: Pos2, to: Pos2, ratio: Option<f32>, src_w: f32, src_h: f32) -> Rect {
    let mut d = to - anchor;
    if let Some(ar) = ratio {
        // follow the dominant drag direction, keep the signs
        let w = d.x.abs().max(d.y.abs() * ar);
        let h = w / ar;
        d = Vec2::new(w * d.x.signum(), h * d.y.signum());
        // shrink to fit the frame from the anchor
        let max_w = if d.x >= 0.0 { src_w - anchor.x } else { anchor.x };
        let max_h = if d.y >= 0.0 { src_h - anchor.y } else { anchor.y };
        let k = (max_w / d.x.abs().max(1e-3)).min(max_h / d.y.abs().max(1e-3)).min(1.0);
        d *= k;
    }
    let r = Rect::from_two_pos(anchor, anchor + d);
    Rect::from_min_max(
        Pos2::new(r.min.x.clamp(0.0, src_w), r.min.y.clamp(0.0, src_h)),
        Pos2::new(r.max.x.clamp(0.0, src_w), r.max.y.clamp(0.0, src_h)),
    )
}

/// Largest rect with `ratio` centred inside `r`.
pub fn fit_aspect(r: Rect, ratio: f32) -> Rect {
    let (w, h) = (r.width(), r.height());
    let size = if w / h > ratio { Vec2::new(h * ratio, h) } else { Vec2::new(w, w / ratio) };
    Rect::from_center_size(r.center(), size)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h))
    }

    #[test]
    fn graph_chains_labels() {
        let fx = Effects {
            regions: vec![
                Region { kind: RegionKind::Box { color: [255, 0, 16] }, rect: rect(11.0, 20.0, 101.0, 50.0) },
                Region { kind: RegionKind::Blur { strength: 20.0 }, rect: rect(100.0, 100.0, 200.0, 80.0) },
            ],
            crop: Some(rect(0.0, 0.0, 1280.0, 720.0)),
            crop_aspect: Aspect::Free,
        };
        let g = fx.graph("v", "vfx", 1920, 1080, true).unwrap();
        assert!(g.starts_with("[v]drawbox=x=12:y=20:w=100:h=50:color=0xFF0010@1:t=fill[fx1];"), "{g}");
        assert!(g.contains("[fx1]split=2[fx3][fx4];[fx4]crop=200:80:100:100,gblur=sigma=20.0:steps=3[fx5];[fx3][fx5]overlay=100:100[fx2]"), "{g}");
        assert!(g.ends_with("[fx2]crop=1280:720:0:0[vfx]"), "{g}");
        // preview leaves the crop out
        let p = fx.graph("in", "out", 1920, 1080, false).unwrap();
        assert!(p.ends_with("overlay=100:100[out]"), "{p}");
        assert!(Effects::default().graph("v", "o", 10, 10, true).is_none());
    }

    #[test]
    fn even_and_clamped() {
        assert_eq!(even_rect(rect(-10.0, 3.0, 50.0, 2000.0), 1920, 1080), (0, 4, 40, 1076));
        assert_eq!(Effects { crop: Some(rect(1.0, 1.0, 641.0, 361.0)), ..Default::default() }.output_size(1920, 1080), (640, 360));
    }

    #[test]
    fn mapping_roundtrip() {
        let m = Mapping { screen: video_rect(rect(0.0, 0.0, 1000.0, 1000.0), 1920, 1080), src_w: 1920.0, src_h: 1080.0 };
        assert!((m.screen.height() - 562.5).abs() < 0.01);
        let p = Pos2::new(960.0, 540.0);
        let back = m.to_src(m.to_screen(p));
        assert!((back - p).length() < 0.01);
    }

    #[test]
    fn aspect_drag_stays_in_frame() {
        let r = drag_rect(Pos2::new(1800.0, 900.0), Pos2::new(2500.0, 1000.0), Some(16.0 / 9.0), 1920.0, 1080.0);
        assert!(r.max.x <= 1920.0 && r.max.y <= 1080.0);
        assert!((r.width() / r.height() - 16.0 / 9.0).abs() < 0.01);
        let f = fit_aspect(rect(0.0, 0.0, 1920.0, 1080.0), 9.0 / 16.0);
        assert!((f.height() - 1080.0).abs() < 0.01 && (f.width() - 607.5).abs() < 0.01);
    }
}
