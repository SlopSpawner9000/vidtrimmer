//! Editing boxes / blurs / crop on top of the video, and keeping mpv's live preview in sync.

use crate::effects::{self, Aspect, Effects, Mapping, Region, RegionKind};
use crate::player::Player;
use eframe::egui::{self, Color32, CursorIcon, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    Box,
    Blur,
    Crop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sel {
    Region(usize),
    Crop,
}

#[derive(Clone, Copy)]
enum Drag {
    /// moving: pointer offset from the rect's top-left, in source px
    Move { target: Sel, grab: Vec2 },
    /// resizing / creating from a fixed corner
    Resize { target: Sel, anchor: Pos2 },
}

const HANDLE_PX: f32 = 7.0;
const C_SEL: Color32 = Color32::from_rgb(90, 160, 240);
const C_CROP: Color32 = Color32::from_rgb(240, 200, 70);

pub struct FxEditor {
    pub tool: Option<Tool>,
    pub sel: Option<Sel>,
    drag: Option<Drag>,
    /// colour / strength for new regions
    box_color: [u8; 3],
    blur_strength: f32,
    /// let mpv apply the real filters while editing
    pub preview: bool,
    /// filter string currently set on mpv
    applied_vf: Option<String>,
}

impl Default for FxEditor {
    fn default() -> Self {
        Self {
            tool: None,
            sel: None,
            drag: None,
            box_color: effects::DEFAULT_BOX_COLOR,
            blur_strength: effects::DEFAULT_BLUR,
            preview: true,
            applied_vf: None,
        }
    }
}

impl FxEditor {
    /// Forget selection / drag (new file).
    pub fn reset(&mut self) {
        self.sel = None;
        self.drag = None;
        self.applied_vf = None;
    }

    fn rect_of(effects: &Effects, s: Sel) -> Option<Rect> {
        match s {
            Sel::Region(i) => effects.regions.get(i).map(|r| r.rect),
            Sel::Crop => effects.crop,
        }
    }

    fn set_rect(effects: &mut Effects, s: Sel, r: Rect) {
        match s {
            Sel::Region(i) => {
                if let Some(reg) = effects.regions.get_mut(i) {
                    reg.rect = r;
                }
            }
            Sel::Crop => effects.crop = Some(r),
        }
    }

    /// Delete the selection. Returns true if something was removed.
    pub fn delete_selected(&mut self, effects: &mut Effects) -> bool {
        match self.sel.take() {
            Some(Sel::Region(i)) if i < effects.regions.len() => {
                effects.regions.remove(i);
                true
            }
            Some(Sel::Crop) if effects.crop.is_some() => {
                effects.crop = None;
                true
            }
            _ => false,
        }
    }

    /// Esc: deselect first, then leave the tool. Returns true if it did something.
    pub fn escape(&mut self) -> bool {
        if self.sel.take().is_some() {
            true
        } else {
            self.tool.take().is_some()
        }
    }

    /// The effects row under the controls.
    pub fn row(&mut self, ui: &mut egui::Ui, effects: &mut Effects, enabled: bool, src_w: u32, src_h: u32) {
        ui.add_enabled_ui(enabled, |ui| {
            ui.horizontal(|ui| {
                ui.label("Effects");
                for (tool, label, tip) in [
                    (Tool::Box, "Box", "draw solid boxes to cover things"),
                    (Tool::Blur, "Blur", "draw blurred areas"),
                    (Tool::Crop, "Crop", "keep only part of the frame"),
                ] {
                    if ui.selectable_label(self.tool == Some(tool), label).on_hover_text(tip).clicked() {
                        self.tool = if self.tool == Some(tool) { None } else { Some(tool) };
                        self.sel = match self.tool {
                            Some(Tool::Crop) if effects.crop.is_some() => Some(Sel::Crop),
                            _ => None,
                        };
                    }
                }
                ui.separator();

                // properties of the selection, or of the next region drawn with the tool
                let sel_kind = match self.sel {
                    Some(Sel::Region(i)) => effects.regions.get(i).map(|r| r.kind),
                    _ => None,
                };
                match (sel_kind, self.tool) {
                    (Some(RegionKind::Box { .. }), _) | (None, Some(Tool::Box)) if self.sel != Some(Sel::Crop) => {
                        let mut c = match sel_kind {
                            Some(RegionKind::Box { color }) => color,
                            _ => self.box_color,
                        };
                        ui.label("colour");
                        if ui.color_edit_button_srgb(&mut c).changed() {
                            self.box_color = c;
                            if let Some(Sel::Region(i)) = self.sel
                                && let Some(r) = effects.regions.get_mut(i)
                            {
                                r.kind = RegionKind::Box { color: c };
                            }
                        }
                    }
                    (Some(RegionKind::Blur { .. }), _) | (None, Some(Tool::Blur)) if self.sel != Some(Sel::Crop) => {
                        let mut s = match sel_kind {
                            Some(RegionKind::Blur { strength }) => strength,
                            _ => self.blur_strength,
                        };
                        if ui.add(egui::Slider::new(&mut s, 5.0..=80.0).text("strength")).changed() {
                            self.blur_strength = s;
                            if let Some(Sel::Region(i)) = self.sel
                                && let Some(r) = effects.regions.get_mut(i)
                            {
                                r.kind = RegionKind::Blur { strength: s };
                            }
                        }
                    }
                    _ if self.tool == Some(Tool::Crop) || self.sel == Some(Sel::Crop) => {
                        ui.label("aspect");
                        let before = effects.crop_aspect;
                        egui::ComboBox::from_id_salt("crop_aspect")
                            .selected_text(effects.crop_aspect.label())
                            .width(60.0)
                            .show_ui(ui, |ui| {
                                for a in Aspect::ALL {
                                    ui.selectable_value(&mut effects.crop_aspect, a, a.label());
                                }
                            });
                        if effects.crop_aspect != before
                            && let (Some(ratio), Some(c)) = (effects.crop_aspect.ratio(), effects.crop)
                        {
                            effects.crop = Some(effects::fit_aspect(c, ratio));
                        }
                        if ui.add_enabled(effects.crop.is_some(), egui::Button::new("Reset")).on_hover_text("remove the crop").clicked() {
                            effects.crop = None;
                            self.sel = None;
                        }
                    }
                    _ => {
                        ui.weak("pick a tool, then drag on the video");
                    }
                }
                if self.sel.is_some() && ui.button("Remove").on_hover_text("remove the selected region  (Del)").clicked() {
                    self.delete_selected(effects);
                }

                ui.separator();
                let boxes = effects.regions.iter().filter(|r| matches!(r.kind, RegionKind::Box { .. })).count();
                let blurs = effects.regions.len() - boxes;
                let mut summary = Vec::new();
                if boxes > 0 {
                    summary.push(format!("{boxes} box{}", if boxes == 1 { "" } else { "es" }));
                }
                if blurs > 0 {
                    summary.push(format!("{blurs} blur{}", if blurs == 1 { "" } else { "s" }));
                }
                if let Some(c) = effects.crop {
                    // the size the export will really have (even-rounded)
                    let (_, _, w, h) = effects::even_rect(c, src_w, src_h);
                    summary.push(format!("crop {w}×{h}"));
                }
                if summary.is_empty() {
                    ui.weak("none");
                } else {
                    ui.monospace(summary.join(" · "));
                    if ui.button("Clear").on_hover_text("remove all effects").clicked() {
                        *effects = Effects { crop_aspect: effects.crop_aspect, ..Default::default() };
                        self.sel = None;
                    }
                }
                ui.checkbox(&mut self.preview, "preview").on_hover_text("show boxes and blurs as they'll be exported");
            });
        });
    }

    /// Draw the overlay on the video and, while a tool is active, handle drawing/moving/resizing.
    /// Returns true when the pointer interaction was used (so the click shouldn't toggle playback).
    pub fn overlay(&mut self, ui: &mut egui::Ui, area: Rect, effects: &mut Effects, src_w: u32, src_h: u32) -> bool {
        if src_w == 0 || src_h == 0 {
            return false;
        }
        let m = Mapping { screen: effects::video_rect(area, src_w, src_h), src_w: src_w as f32, src_h: src_h as f32 };
        let painter = ui.painter_at(area);
        let editing = self.tool.is_some();
        let mpv_shows = self.preview && self.applied_vf.is_some();

        // regions
        for (i, r) in effects.regions.iter().enumerate() {
            let sr = m.rect_to_screen(r.rect);
            let dragged_now = self.drag.is_some() && self.sel == Some(Sel::Region(i));
            // mpv renders the real effect once the drag ends; until then (or with preview off) draw it ourselves
            if !mpv_shows || dragged_now {
                match r.kind {
                    RegionKind::Box { color: [cr, cg, cb] } => {
                        painter.rect_filled(sr, 0.0, Color32::from_rgb(cr, cg, cb));
                    }
                    RegionKind::Blur { .. } => {
                        painter.rect_filled(sr, 0.0, Color32::from_white_alpha(60));
                        painter.text(sr.center(), egui::Align2::CENTER_CENTER, "blur", egui::FontId::proportional(14.0), Color32::WHITE);
                    }
                }
            }
            if editing {
                let sel = self.sel == Some(Sel::Region(i));
                painter.rect_stroke(sr, 0.0, Stroke::new(if sel { 2.0 } else { 1.0 }, if sel { C_SEL } else { Color32::from_white_alpha(140) }), StrokeKind::Outside);
            }
        }

        // crop: dim what gets cut away
        if let Some(c) = effects.crop {
            let sc = m.rect_to_screen(c);
            let v = m.screen;
            let dim = Color32::from_black_alpha(if editing { 150 } else { 200 });
            for r in [
                Rect::from_min_max(v.min, Pos2::new(v.max.x, sc.min.y)),
                Rect::from_min_max(Pos2::new(v.min.x, sc.max.y), v.max),
                Rect::from_min_max(Pos2::new(v.min.x, sc.min.y), Pos2::new(sc.min.x, sc.max.y)),
                Rect::from_min_max(Pos2::new(sc.max.x, sc.min.y), Pos2::new(v.max.x, sc.max.y)),
            ] {
                painter.rect_filled(r, 0.0, dim);
            }
            if editing {
                let sel = self.sel == Some(Sel::Crop);
                painter.rect_stroke(sc, 0.0, Stroke::new(if sel { 2.0 } else { 1.0 }, C_CROP), StrokeKind::Outside);
                let (_, _, w, h) = effects::even_rect(c, src_w, src_h);
                painter.text(sc.left_top() + Vec2::new(4.0, 4.0), egui::Align2::LEFT_TOP, format!("{w}×{h}"), egui::FontId::monospace(12.0), C_CROP);
            }
        }

        // handles on the selection
        if editing && let Some(s) = self.sel && let Some(r) = Self::rect_of(effects, s) {
            for c in corners(m.rect_to_screen(r)) {
                painter.rect_filled(Rect::from_center_size(c, Vec2::splat(HANDLE_PX * 1.4)), 1.0, Color32::WHITE);
            }
        }

        if !editing {
            return false;
        }
        self.interact(ui, area, &m, effects)
    }

    fn interact(&mut self, ui: &mut egui::Ui, area: Rect, m: &Mapping, effects: &mut Effects) -> bool {
        let resp = ui.allocate_rect(area, Sense::click_and_drag());
        let tool = self.tool.unwrap();
        let ratio = effects.crop_aspect.ratio();

        // which handle / region is under the pointer
        let hit = |pos: Pos2, effects: &Effects, sel: Option<Sel>| -> Option<Drag> {
            let p = m.to_src(pos);
            if let Some(s) = sel
                && let Some(r) = Self::rect_of(effects, s)
            {
                let sr = m.rect_to_screen(r);
                let cs = corners(sr);
                let src_corners = corners(r);
                for k in 0..4 {
                    if cs[k].distance(pos) <= HANDLE_PX * 1.5 {
                        return Some(Drag::Resize { target: s, anchor: src_corners[(k + 2) % 4] });
                    }
                }
            }
            match tool {
                Tool::Crop => effects
                    .crop
                    .filter(|c| c.contains(p))
                    .map(|c| Drag::Move { target: Sel::Crop, grab: p - c.min }),
                _ => effects
                    .regions
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, r)| r.rect.contains(p))
                    .map(|(i, r)| Drag::Move { target: Sel::Region(i), grab: p - r.rect.min }),
            }
        };

        if let Some(pos) = resp.hover_pos() {
            let icon = match self.drag.or_else(|| hit(pos, effects, self.sel)) {
                Some(Drag::Resize { .. }) => CursorIcon::ResizeNwSe,
                Some(Drag::Move { .. }) => CursorIcon::Grab,
                None => CursorIcon::Crosshair,
            };
            ui.ctx().set_cursor_icon(icon);
        }

        if resp.drag_started()
            // decide what's grabbed where the button went down, not where the pointer is once the
            // drag threshold is crossed (a quick drag can already be several pixels further)
            && let Some(pos) = ui.input(|i| i.pointer.press_origin()).or_else(|| resp.interact_pointer_pos())
        {
            let p = m.to_src(pos);
            self.drag = Some(match hit(pos, effects, self.sel) {
                Some(d) => {
                    self.sel = Some(match d {
                        Drag::Move { target, .. } | Drag::Resize { target, .. } => target,
                    });
                    d
                }
                None => {
                    // start a new region / crop at the pointer
                    let start = Rect::from_min_size(p, Vec2::ZERO);
                    let target = match tool {
                        Tool::Crop => {
                            effects.crop = Some(start);
                            Sel::Crop
                        }
                        Tool::Box | Tool::Blur => {
                            let kind = if tool == Tool::Box {
                                RegionKind::Box { color: self.box_color }
                            } else {
                                RegionKind::Blur { strength: self.blur_strength }
                            };
                            effects.regions.push(Region { kind, rect: start });
                            Sel::Region(effects.regions.len() - 1)
                        }
                    };
                    self.sel = Some(target);
                    Drag::Resize { target, anchor: p }
                }
            });
        }

        if resp.dragged()
            && let (Some(d), Some(pos)) = (self.drag, resp.interact_pointer_pos())
        {
            let p = m.to_src(pos);
            match d {
                Drag::Move { target, grab } => {
                    if let Some(r) = Self::rect_of(effects, target) {
                        let moved = effects::clamp_move(Rect::from_min_size(p - grab, r.size()), m.src_w, m.src_h);
                        Self::set_rect(effects, target, moved);
                    }
                }
                Drag::Resize { target, anchor } => {
                    let r = if target == Sel::Crop { ratio } else { None };
                    Self::set_rect(effects, target, effects::drag_rect(anchor, p, r, m.src_w, m.src_h));
                }
            }
        }

        if resp.drag_stopped() {
            // drop regions that ended up too small (e.g. a click-drag of a few pixels)
            if let Some(s) = self.sel
                && let Some(r) = Self::rect_of(effects, s)
                && (r.width() < effects::MIN_SIZE || r.height() < effects::MIN_SIZE)
            {
                self.delete_selected(effects);
            }
            self.drag = None;
        }

        if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            self.sel = match hit(pos, effects, None) {
                Some(Drag::Move { target, .. }) => Some(target),
                _ => None,
            };
        }
        true
    }

    /// Keep mpv's video filter in line with the effects (boxes + blurs; the crop is shown as dimming).
    /// Skipped while dragging so mpv isn't re-initialised every frame.
    pub fn sync_preview(&mut self, player: &mut Player, effects: &Effects, src_w: u32, src_h: u32) {
        if self.drag.is_some() {
            return;
        }
        let want = if self.preview { effects.graph("in", "out", src_w, src_h, false) } else { None };
        if want != self.applied_vf {
            player.set_video_filter(want.as_deref());
            self.applied_vf = want;
        }
    }
}

/// top-left, top-right, bottom-right, bottom-left (opposite corner = (k + 2) % 4)
fn corners(r: Rect) -> [Pos2; 4] {
    [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom()]
}
