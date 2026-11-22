//! Stitching several clips into one timeline: adding / removing / aligning clips, the clips row,
//! and the before/after comparison window for lining up a join by eye.

use super::{App, C_ERR, Loaded, fmt_time};
use crate::export::{self, Source};
use crate::timeline::{self, Placement, Timeline};
use eframe::egui::{self, Color32};
use std::path::PathBuf;
use std::sync::mpsc::channel;

pub const C_STITCH: Color32 = Color32::from_rgb(220, 90, 220);
/// width of the comparison frames
const COMPARE_W: u32 = 640;

pub struct Compare {
    pub join: usize,
    pub images: Option<[egui::TextureHandle; 2]>,
    pub error: Option<String>,
    pub loading: bool,
}

impl App {
    /// Open / add files according to the stitch setting.
    pub(super) fn open_paths(&mut self, ctx: &egui::Context, mut paths: Vec<PathBuf>) {
        paths.retain(|p| p.is_file());
        if paths.is_empty() {
            return;
        }
        // stitching off (or a single file into an empty window): plain open
        if !self.settings.stitch_clips || (self.timeline.is_empty() && paths.len() == 1) {
            let first = paths.swap_remove(0);
            self.open(ctx, first);
        } else {
            self.add_clips(ctx, paths);
        }
    }

    /// Add clips to the timeline (or start a new stitched timeline), aligning in the background.
    pub(super) fn add_clips(&mut self, ctx: &egui::Context, paths: Vec<PathBuf>) {
        if self.exporting.is_some() {
            self.set_status("wait for the export to finish first", C_ERR);
            return;
        }
        let paths: Vec<PathBuf> = paths.into_iter().map(|p| std::fs::canonicalize(&p).unwrap_or(p)).collect();
        let existing: Vec<Source> = self.timeline.clips.iter().map(|c| c.src.clone()).collect();
        if existing.is_empty() {
            self.reset_for_new_media();
        }
        self.start_assembly(ctx, existing, paths);
    }

    /// Re-run alignment over the current clips (drops manual nudges).
    pub(super) fn realign(&mut self, ctx: &egui::Context) {
        let existing: Vec<Source> = self.timeline.clips.iter().map(|c| c.src.clone()).collect();
        self.start_assembly(ctx, existing, Vec::new());
    }

    fn start_assembly(&mut self, ctx: &egui::Context, existing: Vec<Source>, new_paths: Vec<PathBuf>) {
        self.load_gen += 1;
        let generation = self.load_gen;
        let (tx, rx) = channel();
        self.load_rx = Some(rx);
        self.aligning = true;
        let auto = self.settings.auto_align;
        let ctx2 = ctx.clone();
        self.set_status(if new_paths.is_empty() { "re-aligning clips…" } else { "adding clips…" }, Color32::GRAY);
        std::thread::spawn(move || {
            let status = |m: String| {
                let _ = tx.send(Loaded::Status(generation, m));
                ctx2.request_repaint();
            };
            let mut sources = existing;
            for s in &mut sources {
                if s.keyframes.is_none() && s.info.has_video() {
                    s.keyframes = crate::probe::keyframes(&s.path, s.info.start_time).ok();
                }
            }
            for p in new_paths {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                status(format!("reading {name}"));
                match timeline::load_source(&p) {
                    Ok(s) => {
                        // clips must match the first one to be joined
                        if let Some(first) = sources.first()
                            && let Err(e) = export::check_compatible(&[first.clone(), s.clone()])
                        {
                            status(format!("skipped: {e}"));
                            continue;
                        }
                        if !sources.iter().any(|x| x.path == s.path) {
                            sources.push(s);
                        }
                    }
                    Err(e) => status(format!("{name}: {e}")),
                }
            }
            if sources.is_empty() {
                let _ = tx.send(Loaded::Status(generation, "no usable clips".into()));
                return;
            }
            let tl = if sources.len() == 1 {
                Timeline::single(sources.into_iter().next().unwrap())
            } else {
                timeline::assemble(sources, auto, status)
            };
            let _ = tx.send(Loaded::Timeline(generation, tl.clone()));
            ctx2.request_repaint();
            // repeated-frame counts for fit size, per clip
            for (i, c) in tl.clips.iter().enumerate() {
                if c.src.unique_fps.is_none() && c.src.info.has_video()
                    && let Ok(f) = crate::probe::unique_fps(&c.src.path, c.src.info.duration)
                {
                    let _ = tx.send(Loaded::UniqueFps(generation, i, f));
                    ctx2.request_repaint();
                }
            }
        });
    }

    pub(super) fn remove_clip(&mut self, ctx: &egui::Context, i: usize) {
        if self.timeline.len() <= 1 || self.exporting.is_some() {
            return;
        }
        self.timeline.remove(i);
        self.compare = None;
        self.timeline_changed(ctx, true);
    }

    /// Move the later clip of join `i` (and everything after it) by `dt` seconds.
    pub(super) fn nudge(&mut self, ctx: &egui::Context, join: usize, dt: f64) {
        if join + 1 >= self.timeline.len() || self.exporting.is_some() {
            return;
        }
        self.timeline.shift_from(join + 1, dt);
        self.timeline_changed(ctx, true);
        if self.compare.as_ref().is_some_and(|c| c.join == join) {
            self.request_compare(ctx, join);
        }
    }

    /// Timeline changed: refresh everything derived from it, optionally reloading playback.
    pub(super) fn timeline_changed(&mut self, ctx: &egui::Context, reload: bool) {
        let tl = &self.timeline;
        let Some(first) = tl.clips.first() else { return };
        let mut info = first.src.info.clone();
        info.duration = tl.duration();
        if self.audio_keep.len() != info.audio.len() {
            self.audio_keep = vec![true; info.audio.len()];
            self.audio_listen = (!info.audio.is_empty()).then_some(0);
        }
        self.file = Some(first.src.path.clone());
        self.info = Some(info);
        self.keyframes = tl.keyframes_combined();
        self.unique_fps = tl.unique_fps();
        let name = first.src.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let title = match tl.len() {
            1 => format!("vidtrimmer — {name}"),
            n => format!("vidtrimmer — {name} + {} more", n - 1),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        if reload {
            self.reload_player();
        }
    }

    fn reload_player(&mut self) {
        let Some(p) = self.player.as_mut() else { return };
        let t = p.time;
        let res = if self.timeline.len() == 1 {
            p.load(&self.timeline.clips[0].src.path)
        } else {
            p.load_url(&self.timeline.edl())
        };
        if let Err(e) = res {
            self.set_status(e, C_ERR);
        }
        self.pending_seek = Some(t);
    }

    /// Render the last frame before and the first frame after a stitch, for comparing by eye.
    pub(super) fn request_compare(&mut self, ctx: &egui::Context, join: usize) {
        let tl = &self.timeline;
        if join + 1 >= tl.len() {
            return;
        }
        let (a, b) = (&tl.clips[join], &tl.clips[join + 1]);
        let s = tl.stitches[join];
        let fps = if a.src.info.fps > 0.0 { a.src.info.fps } else { 30.0 };
        let shots = [(a.src.path.clone(), (s - a.offset - 1.0 / fps).max(0.0)), (b.src.path.clone(), (s - b.offset).max(0.0))];
        let (w, h) = (a.src.info.width.max(2), a.src.info.height.max(2));
        let ch = ((COMPARE_W as f64 * h as f64 / w as f64 / 2.0).round() as u32 * 2).max(2);
        self.compare = Some(Compare { join, images: self.compare.take().and_then(|c| c.images), error: None, loading: true });
        let generation = self.load_gen;
        let (tx, rx) = channel();
        self.compare_rx = Some(rx);
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let grab = |(path, t): &(PathBuf, f64)| -> Result<egui::ColorImage, String> {
                let out = crate::sys::command("ffmpeg")
                    .args(["-hide_banner", "-nostdin", "-v", "error", "-ss", &format!("{t:.6}"), "-i"])
                    .arg(path)
                    .args(["-frames:v", "1", "-vf", &format!("scale={COMPARE_W}:{ch}:flags=bicubic"), "-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                    .output()
                    .map_err(|e| e.to_string())?;
                let need = (COMPARE_W * ch * 3) as usize;
                if out.stdout.len() < need {
                    return Err("could not read the frame".into());
                }
                Ok(egui::ColorImage::from_rgb([COMPARE_W as usize, ch as usize], &out.stdout[..need]))
            };
            let res = grab(&shots[0]).and_then(|x| Ok([x, grab(&shots[1])?]));
            let _ = tx.send(Loaded::Compare(generation, join, res));
            ctx2.request_repaint();
        });
    }

    /// The clips row (stitching on, or more than one clip loaded).
    pub(super) fn clips_row(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let n = self.timeline.len();
        let mut action: Option<ClipAction> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label("Clips");
            for i in 0..n {
                let c = &self.timeline.clips[i];
                let name = c.src.path.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                ui.group(|ui| {
                    ui.monospace(format!("{}·{}", i + 1, name)).on_hover_text(format!(
                        "{}\n{} long, at {} on the timeline",
                        c.src.path.display(),
                        fmt_time(c.src.info.duration),
                        fmt_time(c.offset)
                    ));
                    if n > 1 && ui.small_button("×").on_hover_text("remove this clip").clicked() {
                        action = Some(ClipAction::Remove(i));
                    }
                });
                if i + 1 < n {
                    let (lo, hi) = self.timeline.stitch_range(i);
                    let next = &self.timeline.clips[i + 1];
                    let how = match next.placed {
                        Placement::Matched { .. } => "matched",
                        Placement::Manual => "manual",
                        Placement::BackToBack => "back to back",
                    };
                    let text = if hi > lo { format!("overlap {:.2}s ({how})", hi - lo) } else { how.to_string() };
                    ui.colored_label(C_STITCH, "|").on_hover_text("join");
                    ui.weak(text);
                    let frame = 1.0 / if next.src.info.fps > 0.0 { next.src.info.fps } else { 30.0 };
                    for (label, dt, tip) in [
                        ("-0.1s", -0.1, "move the later clip 0.1 s earlier"),
                        ("-1f", -frame, "move the later clip one frame earlier"),
                        ("+1f", frame, "move the later clip one frame later"),
                        ("+0.1s", 0.1, "move the later clip 0.1 s later"),
                    ] {
                        if ui.small_button(label).on_hover_text(tip).clicked() {
                            action = Some(ClipAction::Nudge(i, dt));
                        }
                    }
                    if ui.small_button("go").on_hover_text("jump to just before the stitch").clicked() {
                        action = Some(ClipAction::Go(i));
                    }
                    if ui.small_button("compare").on_hover_text("show the frames either side of the stitch").clicked() {
                        action = Some(ClipAction::Compare(i));
                    }
                }
            }
            ui.separator();
            if ui.button("Add clips…").clicked() {
                action = Some(ClipAction::Add);
            }
            if n > 1 && ui.button("Realign").on_hover_text("line the clips up again automatically").clicked() {
                action = Some(ClipAction::Realign);
            }
            if self.aligning {
                ui.spinner();
            }
        });
        match action {
            Some(ClipAction::Remove(i)) => self.remove_clip(ctx, i),
            Some(ClipAction::Nudge(i, dt)) => self.nudge(ctx, i, dt),
            Some(ClipAction::Go(i)) => {
                if let Some(p) = self.player.as_mut() {
                    p.pause();
                    p.seek((self.timeline.stitches[i] - 0.5).max(0.0));
                }
            }
            Some(ClipAction::Compare(i)) => self.request_compare(ctx, i),
            Some(ClipAction::Add) => {
                if let Some(paths) = self.file_dialog().pick_files() {
                    self.add_clips(ctx, paths);
                }
            }
            Some(ClipAction::Realign) => self.realign(ctx),
            None => {}
        }
    }

    /// Floating window with the frames either side of a stitch.
    pub(super) fn compare_window(&mut self, ctx: &egui::Context) {
        let Some(cmp) = &self.compare else { return };
        let join = cmp.join;
        if join + 1 >= self.timeline.len() {
            self.compare = None;
            return;
        }
        let mut open = true;
        let mut action: Option<f64> = None;
        let frame = 1.0 / self.timeline.clips[join + 1].src.info.fps.max(1.0);
        egui::Window::new(format!("Stitch: clip {} to clip {}", join + 1, join + 2))
            .open(&mut open)
            .resizable(true)
            .default_width(2.0 * COMPARE_W as f32 + 40.0)
            .show(ctx, |ui| {
                ui.label("Last frame of the earlier clip  |  first frame of the later clip. If they line up, these are consecutive moments (e.g. an on-screen timer continues).");
                if let Some(e) = &cmp.error {
                    ui.colored_label(C_ERR, e);
                }
                if let Some([a, b]) = &cmp.images {
                    let avail = ui.available_width();
                    let w = ((avail - 12.0) / 2.0).clamp(160.0, COMPARE_W as f32 * 1.5);
                    let size = egui::vec2(w, w * a.size()[1] as f32 / a.size()[0] as f32);
                    ui.horizontal(|ui| {
                        ui.add(egui::Image::new(a).fit_to_exact_size(size));
                        ui.add(egui::Image::new(b).fit_to_exact_size(size));
                    });
                } else if cmp.loading {
                    ui.spinner();
                }
                ui.horizontal(|ui| {
                    ui.label("move the later clip:");
                    for (label, dt) in [("-0.1s", -0.1), ("-1 frame", -frame), ("+1 frame", frame), ("+0.1s", 0.1)] {
                        if ui.button(label).clicked() {
                            action = Some(dt);
                        }
                    }
                    if cmp.loading {
                        ui.spinner();
                    }
                });
            });
        if !open {
            self.compare = None;
        } else if let Some(dt) = action {
            self.nudge(ctx, join, dt);
        }
    }

    /// Apply a finished comparison render.
    pub(super) fn compare_loaded(&mut self, ctx: &egui::Context, join: usize, res: Result<[egui::ColorImage; 2], String>) {
        let Some(cmp) = self.compare.as_mut().filter(|c| c.join == join) else { return };
        cmp.loading = false;
        match res {
            Ok([a, b]) => {
                let opts = egui::TextureOptions::LINEAR;
                cmp.images = Some([ctx.load_texture("stitch_a", a, opts), ctx.load_texture("stitch_b", b, opts)]);
                cmp.error = None;
            }
            Err(e) => cmp.error = Some(e),
        }
    }
}

enum ClipAction {
    Remove(usize),
    Nudge(usize, f64),
    Go(usize),
    Compare(usize),
    Add,
    Realign,
}
