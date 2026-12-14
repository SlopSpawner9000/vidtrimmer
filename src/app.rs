mod stitch;

use crate::export::{self, Job, Msg, Source};
use crate::timeline::Timeline;
use crate::player::Player;
use crate::probe::{self, MediaInfo};
use stitch::{C_STITCH, Compare};
use crate::sections::Sections;
use crate::settings::{CutMode, PRESETS, Settings};
use eframe::egui::{self, Color32, Key, Pos2, Rect, Sense, Stroke, Vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::Arc;

const TIMELINE_H: f32 = 64.0;
const EDGE_GRAB_PX: f32 = 6.0;

const C_BG: Color32 = Color32::from_rgb(18, 18, 20);
const C_TRACK: Color32 = Color32::from_rgb(34, 35, 40);
const C_SECTION: Color32 = Color32::from_rgb(52, 120, 200);
const C_SECTION_SEL: Color32 = Color32::from_rgb(90, 160, 240);
const C_SNAP: Color32 = Color32::from_rgba_premultiplied(40, 70, 110, 140);
const C_PENDING: Color32 = Color32::from_rgb(230, 190, 60);
const C_PLAYHEAD: Color32 = Color32::from_rgb(235, 70, 70);
const C_KEYFRAME: Color32 = Color32::from_rgb(90, 92, 100);
const C_OK: Color32 = Color32::from_rgb(110, 200, 120);
const C_ERR: Color32 = Color32::from_rgb(235, 100, 90);

enum Loaded {
    /// single file probed (keyframes / unique fps follow)
    Single(u64, Result<Source, String>),
    Keyframes(u64, usize, Vec<f64>),
    UniqueFps(u64, usize, f64),
    /// stitched timeline assembled
    Timeline(u64, Timeline),
    Status(u64, String),
    Compare(u64, usize, Result<[egui::ColorImage; 2], String>),
}

struct Exporting {
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    frac: f32,
    stage: String,
    output: PathBuf,
}

#[derive(Clone, Copy)]
enum Drag {
    Scrub,
    Edge { idx: usize, is_start: bool },
    /// a stitch marker between clip i and i+1
    Stitch(usize),
}

pub struct App {
    settings: Settings,
    player: Option<Player>,
    player_err: Option<String>,
    sections: Sections,
    file: Option<PathBuf>,
    info: Option<MediaInfo>,
    keyframes: Option<Vec<f64>>,
    /// frames per second that actually change (see probe::unique_fps); measured after loading
    unique_fps: Option<f64>,
    load_gen: u64,
    load_rx: Option<Receiver<Loaded>>,
    exporting: Option<Exporting>,
    status: String,
    status_color: Color32,
    show_settings: bool,
    drag: Option<Drag>,
    was_playing_before_scrub: bool,
    /// Wayland file drops (winit only handles drops on X11/Windows/macOS)
    drop_target: Option<crate::wayland_dnd::DropTarget>,
    /// boxes / blurs / crop for the current file
    effects: crate::effects::Effects,
    fx: crate::fx_ui::FxEditor,
    /// widths of the left / right control groups last frame, to decide on one or two rows
    controls_width: (f32, f32),
    /// Per source audio track: include in the export?
    audio_keep: Vec<bool>,
    /// Audio track currently played back (index among audio tracks).
    audio_listen: Option<usize>,
    /// the loaded clip(s); `file` / `info` / `keyframes` / `unique_fps` above are derived from it
    timeline: Timeline,
    /// seek here once a reloaded timeline is playable
    pending_seek: Option<f64>,
    /// background alignment running
    aligning: bool,
    compare: Option<Compare>,
    compare_rx: Option<Receiver<Loaded>>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, files: Vec<PathBuf>) -> Self {
        style(&cc.egui_ctx);
        let settings = Settings::load();
        let (player, player_err) = match Player::new(cc, settings.hwdec, settings.volume) {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e)),
        };
        let mut app = Self {
            settings,
            player,
            player_err,
            sections: Sections::default(),
            file: None,
            info: None,
            keyframes: None,
            unique_fps: None,
            load_gen: 0,
            load_rx: None,
            exporting: None,
            status: "Drop a video here, or press Ctrl+O".into(),
            status_color: Color32::GRAY,
            show_settings: false,
            drag: None,
            was_playing_before_scrub: false,
            audio_keep: Vec::new(),
            audio_listen: None,
            drop_target: crate::wayland_dnd::start(cc),
            controls_width: (0.0, 0.0),
            effects: crate::effects::Effects::default(),
            fx: crate::fx_ui::FxEditor::default(),
            timeline: Timeline::default(),
            pending_seek: None,
            aligning: false,
            compare: None,
            compare_rx: None,
        };
        match files.len() {
            0 => {}
            1 => app.open(&cc.egui_ctx, files.into_iter().next().unwrap()),
            // several files at launch (e.g. "Open with" on a selection): stitch them
            _ => app.add_clips(&cc.egui_ctx, files),
        }
        app
    }

    fn set_status(&mut self, msg: impl Into<String>, color: Color32) {
        self.status = msg.into();
        self.status_color = color;
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        if self.exporting.is_some() {
            self.set_status("wait for the export to finish first", C_ERR);
            return;
        }
        if !path.is_file() {
            self.set_status(format!("not a file: {}", path.display()), C_ERR);
            return;
        }
        // absolute, so output paths and the status line are unambiguous
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        let Some(player) = self.player.as_mut() else { return };
        if let Err(e) = player.load(&path) {
            self.set_status(e, C_ERR);
            return;
        }
        self.reset_for_new_media();
        self.load_gen += 1;
        let generation = self.load_gen;
        let (tx, rx) = channel();
        self.load_rx = Some(rx);
        let p = path.clone();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let info = probe::probe(&p);
            let start = info.as_ref().map(|i| i.start_time).unwrap_or(0.0);
            let info_duration = info.as_ref().map(|i| i.duration).unwrap_or(0.0);
            let has_video = info.as_ref().map(|i| i.has_video()).unwrap_or(false);
            let src = info.map(|info| Source { path: p.clone(), info, keyframes: None, unique_fps: None });
            let _ = tx.send(Loaded::Single(generation, src));
            ctx2.request_repaint();
            if has_video && let Ok(k) = probe::keyframes(&p, start) {
                let _ = tx.send(Loaded::Keyframes(generation, 0, k));
                ctx2.request_repaint();
            }
            // decodes the whole video (~5s per minute of 1080p), so it goes last
            let duration = info_duration;
            if has_video && let Ok(f) = probe::unique_fps(&p, duration) {
                let _ = tx.send(Loaded::UniqueFps(generation, 0, f));
                ctx2.request_repaint();
            }
        });
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("vidtrimmer — {name}")));
        self.set_status(format!("opened {name}"), Color32::GRAY);
        self.file = Some(path);
    }

    /// Forget everything about the previous media.
    fn reset_for_new_media(&mut self) {
        self.sections.clear_all();
        self.file = None;
        self.info = None;
        self.keyframes = None;
        self.unique_fps = None;
        self.timeline = Timeline::default();
        self.effects = crate::effects::Effects::default();
        self.fx.reset();
        self.audio_keep.clear();
        self.audio_listen = None;
        self.compare = None;
        self.aligning = false;
    }

    fn file_dialog(&self) -> rfd::FileDialog {
        let mut dlg = rfd::FileDialog::new()
            .set_title("Open video")
            .add_filter("Video", &["mp4", "mkv", "mov", "webm", "avi", "ts", "m4v", "flv", "wmv", "mpg", "mpeg"])
            .add_filter("All files", &["*"]);
        if let Some(dir) = self.file.as_ref().and_then(|f| f.parent()) {
            dlg = dlg.set_directory(dir);
        }
        dlg
    }

    fn open_dialog(&mut self, ctx: &egui::Context) {
        if self.settings.stitch_clips {
            if let Some(paths) = self.file_dialog().pick_files() {
                self.open_paths(ctx, paths);
            }
        } else if let Some(p) = self.file_dialog().pick_file() {
            self.open(ctx, p);
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        let mut msgs: Vec<Loaded> = Vec::new();
        for rx in [&self.load_rx, &self.compare_rx].into_iter().flatten() {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        for msg in msgs {
            match msg {
                Loaded::Single(g, res) if g == self.load_gen => match res {
                    Ok(src) => {
                        self.timeline = Timeline::single(src);
                        // playback already has the file loaded
                        self.timeline_changed(ctx, false);
                    }
                    Err(e) => self.set_status(e, C_ERR),
                },
                Loaded::Keyframes(g, i, k) if g == self.load_gen => {
                    if let Some(c) = self.timeline.clips.get_mut(i) {
                        c.src.keyframes = Some(k);
                    }
                    self.keyframes = self.timeline.keyframes_combined();
                }
                Loaded::UniqueFps(g, i, f) if g == self.load_gen => {
                    if let Some(c) = self.timeline.clips.get_mut(i) {
                        c.src.unique_fps = Some(f);
                    }
                    self.unique_fps = self.timeline.unique_fps();
                }
                Loaded::Timeline(g, tl) if g == self.load_gen => {
                    self.aligning = false;
                    let n = tl.len();
                    self.timeline = tl;
                    self.timeline_changed(ctx, true);
                    if n > 1 {
                        self.set_status(format!("{n} clips stitched · {}", fmt_time(self.timeline.duration())), Color32::GRAY);
                    }
                }
                Loaded::Status(g, m) if g == self.load_gen => self.set_status(m, Color32::GRAY),
                Loaded::Compare(g, join, res) if g == self.load_gen => self.compare_loaded(ctx, join, res),
                _ => {}
            }
        }
        let mut finished = None;
        if let Some(ex) = &mut self.exporting {
            while let Ok(msg) = ex.rx.try_recv() {
                match msg {
                    Msg::Progress { frac, stage } => {
                        ex.frac = frac;
                        ex.stage = stage;
                    }
                    Msg::Done(res) => finished = Some(res),
                }
            }
        }
        if let Some(res) = finished {
            self.exporting = None;
            match res {
                Ok(path) => {
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    let mut msg = format!("saved → {}  ({})", path.display(), human_size(size));
                    if self.settings.copy_to_clipboard {
                        match crate::sys::copy_file_to_clipboard(&path) {
                            Ok(()) => msg.push_str("  · copied to clipboard"),
                            Err(e) => msg.push_str(&format!("  · clipboard failed: {e}")),
                        }
                    }
                    self.set_status(msg, C_OK);
                }
                Err(e) if e == "cancelled" => self.set_status("export cancelled", Color32::GRAY),
                Err(e) => self.set_status(e, C_ERR),
            }
        }
    }

    fn start_export(&mut self) {
        if self.exporting.is_some() {
            return;
        }
        let (Some(file), Some(info)) = (self.file.clone(), self.info.clone()) else {
            self.set_status("open a video first", C_ERR);
            return;
        };
        if self.sections.is_empty() {
            self.set_status("mark at least one section first (I = in, O = out)", C_ERR);
            return;
        }
        let output = export::output_path(&file, &self.settings, self.settings.cut_mode, &info, &self.effects);
        let job = Job {
            sources: self.timeline.clips.iter().map(|c| c.src.clone()).collect(),
            parts: self.sections.list().iter().flat_map(|s| self.timeline.parts_for(s.start, s.end)).collect(),
            output: output.clone(),
            mode: self.settings.cut_mode,
            crf: self.settings.crf,
            preset: self.settings.preset.clone(),
            drop_duplicates: self.settings.drop_duplicates,
            effects: self.effects.clone(),
            audio_tracks: self.kept_audio(),
            target_bytes: (self.settings.target_mb * 1e6) as u64,
            allow_downscale: self.settings.allow_downscale,
            unrestricted: self.settings.unrestricted,
            keep_closest: self.settings.keep_closest,
            crunch_audio: self.settings.crunch_audio,
            strip_markers: self.settings.strip_markers,
        };
        let (tx, rx) = channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || export::run(job, tx, c2));
        if let Some(p) = self.player.as_mut() {
            p.pause();
        }
        self.exporting = Some(Exporting { rx, cancel, frac: 0.0, stage: "starting".into(), output });
        self.set_status("exporting…", Color32::GRAY);
    }

    fn duration(&self) -> f64 {
        self.player.as_ref().map(|p| p.duration).unwrap_or(0.0)
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let (cmd, shift) = ctx.input(|i| (i.modifiers.command, i.modifiers.shift));
        let pressed = |k: Key| ctx.input(|i| i.key_pressed(k));

        if cmd && pressed(Key::O) {
            self.open_dialog(ctx);
            return;
        }
        if cmd && (pressed(Key::Y) || (shift && pressed(Key::Z))) {
            if self.sections.redo() {
                self.set_status("redo", Color32::GRAY);
            }
            return;
        }
        if cmd && pressed(Key::Z) {
            if self.sections.undo() {
                self.set_status("undo", Color32::GRAY);
            }
            return;
        }
        if cmd && pressed(Key::A) {
            let d = self.duration();
            if self.sections.select_all(d) {
                self.set_status(format!("whole timeline marked ({})", fmt_time(d)), Color32::GRAY);
            }
            return;
        }
        if cmd {
            return;
        }
        if pressed(Key::Escape) {
            if let Some(ex) = &self.exporting {
                ex.cancel.store(true, Ordering::Relaxed);
            } else if self.fx.escape() {
                // deselected a region / left the effect tool
            } else if self.sections.pending_in.is_some() {
                self.sections.checkpoint();
                self.sections.pending_in = None;
            } else {
                self.sections.selected = None;
            }
        }
        let Some(p) = self.player.as_mut() else { return };
        if !p.loaded {
            return;
        }
        let big = if shift { 5.0 } else { 1.0 };
        if pressed(Key::Space) {
            p.toggle_pause();
        }
        if pressed(Key::ArrowLeft) {
            p.seek_relative(-big);
        }
        if pressed(Key::ArrowRight) {
            p.seek_relative(big);
        }
        if pressed(Key::Comma) {
            p.frame_step(false);
        }
        if pressed(Key::Period) {
            p.frame_step(true);
        }
        if pressed(Key::Home) {
            p.seek(0.0);
        }
        if pressed(Key::End) {
            let d = p.duration;
            p.seek(d);
        }
        let t = p.time;
        if pressed(Key::I) {
            self.sections.mark_in(t);
            self.set_status(format!("in at {}", fmt_time(t)), Color32::GRAY);
        }
        if pressed(Key::O) {
            if self.sections.mark_out(t) {
                self.set_status(
                    format!("{} section(s), {} total", self.sections.list().len(), fmt_time(self.sections.total_len())),
                    Color32::GRAY,
                );
            } else {
                self.set_status("section too short", C_ERR);
            }
        }
        let delete = pressed(Key::Delete) || pressed(Key::Backspace);
        if delete && self.fx.tool.is_some() && self.fx.sel.is_some() {
            self.fx.delete_selected(&mut self.effects);
            self.set_status("effect removed", Color32::GRAY);
        } else if delete
            && let Some(i) = self.sections.selected.or_else(|| self.sections.index_at(t)) {
                self.sections.remove(i);
                self.set_status("section removed", Color32::GRAY);
            }
        if pressed(Key::E) {
            self.start_export();
        }
    }

    fn timeline(&mut self, ui: &mut egui::Ui) {
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), TIMELINE_H), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 0.0, C_BG);
        let dur = self.duration();
        if dur <= 0.0 {
            return;
        }
        let track = Rect::from_min_max(Pos2::new(rect.left() + 4.0, rect.top() + 16.0), Pos2::new(rect.right() - 4.0, rect.bottom() - 6.0));
        let x_of = |t: f64| track.left() + (t / dur) as f32 * track.width();
        let t_of = |x: f32| (((x - track.left()) / track.width()) as f64 * dur).clamp(0.0, dur);
        painter.rect_filled(track, 0.0, C_TRACK);

        // time ruler
        let steps = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0];
        let step = steps.iter().copied().find(|s| (s / dur) as f32 * track.width() >= 70.0).unwrap_or(1800.0);
        let mut t = 0.0;
        while t <= dur {
            let x = x_of(t);
            painter.line_segment([Pos2::new(x, rect.top() + 11.0), Pos2::new(x, track.top())], Stroke::new(1.0, Color32::from_gray(90)));
            painter.text(Pos2::new(x + 3.0, rect.top() + 1.0), egui::Align2::LEFT_TOP, fmt_ruler(t, step), egui::FontId::monospace(10.0), Color32::from_gray(140));
            t += step;
        }

        // keyframe ticks
        if let Some(kfs) = &self.keyframes
            && (kfs.len() as f32) < track.width() / 3.0 {
                for &k in kfs {
                    let x = x_of(k);
                    painter.line_segment([Pos2::new(x, track.bottom() - 5.0), Pos2::new(x, track.bottom())], Stroke::new(1.0, C_KEYFRAME));
                }
            }

        // sections
        let fast = self
            .info
            .as_ref()
            .is_some_and(|i| export::effective_mode(self.settings.cut_mode, i, &self.effects) == CutMode::Fast);
        for (i, s) in self.sections.list().iter().enumerate() {
            if fast && let Some(kfs) = &self.keyframes {
                let snapped = probe::kf_at_or_before(kfs, s.start);
                if snapped < s.start - 1e-3 {
                    // fast mode will actually start here
                    let r = Rect::from_min_max(Pos2::new(x_of(snapped), track.top() + 6.0), Pos2::new(x_of(s.start), track.bottom() - 6.0));
                    painter.rect_filled(r, 0.0, C_SNAP);
                }
            }
            let sel = self.sections.selected == Some(i);
            let r = Rect::from_min_max(Pos2::new(x_of(s.start), track.top()), Pos2::new(x_of(s.end).max(x_of(s.start) + 2.0), track.bottom()));
            painter.rect_filled(r, 0.0, if sel { C_SECTION_SEL } else { C_SECTION });
            let edge = Stroke::new(2.0, Color32::WHITE);
            painter.line_segment([r.left_top(), r.left_bottom()], edge);
            painter.line_segment([r.right_top(), r.right_bottom()], edge);
            if r.width() > 22.0 {
                painter.text(r.left_top() + Vec2::new(4.0, 2.0), egui::Align2::LEFT_TOP, format!("{}", i + 1), egui::FontId::monospace(11.0), Color32::WHITE);
            }
        }

        // stitches between clips: overlap band on top, marker where playback switches clips
        for i in 0..self.timeline.stitches.len() {
            let (lo, hi) = self.timeline.stitch_range(i);
            if hi > lo {
                painter.rect_filled(
                    Rect::from_min_max(Pos2::new(x_of(lo), track.top() - 4.0), Pos2::new(x_of(hi), track.top() - 1.0)),
                    0.0,
                    C_STITCH.gamma_multiply(0.5),
                );
            }
            let x = x_of(self.timeline.stitches[i]);
            painter.line_segment([Pos2::new(x, track.top() - 4.0), Pos2::new(x, track.bottom())], Stroke::new(2.0, C_STITCH));
            painter.add(egui::Shape::convex_polygon(
                vec![Pos2::new(x - 5.0, track.bottom()), Pos2::new(x + 5.0, track.bottom()), Pos2::new(x, track.bottom() - 7.0)],
                C_STITCH,
                Stroke::NONE,
            ));
        }
        let stitch_at = |pos: Pos2, stitches: &[f64]| -> Option<usize> {
            stitches
                .iter()
                .enumerate()
                .map(|(i, &s)| (i, (x_of(s) - pos.x).abs()))
                .filter(|&(_, d)| d <= EDGE_GRAB_PX)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        };

        // pending in point
        let playhead_t = self.player.as_ref().map(|p| p.time).unwrap_or(0.0);
        if let Some(pin) = self.sections.pending_in {
            let (a, b) = (pin.min(playhead_t), pin.max(playhead_t));
            painter.rect_filled(Rect::from_min_max(Pos2::new(x_of(a), track.top()), Pos2::new(x_of(b), track.bottom())), 0.0, C_PENDING.gamma_multiply(0.25));
            let x = x_of(pin);
            painter.line_segment([Pos2::new(x, track.top() - 4.0), Pos2::new(x, track.bottom())], Stroke::new(2.0, C_PENDING));
        }

        // playhead
        let px = x_of(playhead_t);
        painter.line_segment([Pos2::new(px, rect.top() + 10.0), Pos2::new(px, rect.bottom())], Stroke::new(2.0, C_PLAYHEAD));
        painter.add(egui::Shape::convex_polygon(
            vec![Pos2::new(px - 5.0, rect.top() + 9.0), Pos2::new(px + 5.0, rect.top() + 9.0), Pos2::new(px, rect.top() + 15.0)],
            C_PLAYHEAD,
            Stroke::NONE,
        ));

        // --- interaction ---
        let edge_at = |pos: Pos2, list: &[crate::sections::Section]| -> Option<(usize, bool)> {
            let mut best: Option<(usize, bool, f32)> = None;
            for (i, s) in list.iter().enumerate() {
                for (is_start, t) in [(true, s.start), (false, s.end)] {
                    let d = (x_of(t) - pos.x).abs();
                    if d <= EDGE_GRAB_PX && best.is_none_or(|b| d < b.2) {
                        best = Some((i, is_start, d));
                    }
                }
            }
            best.map(|(i, s, _)| (i, s))
        };

        if let Some(pos) = resp.hover_pos() {
            if self.drag.is_none()
                && (edge_at(pos, self.sections.list()).is_some() || stitch_at(pos, &self.timeline.stitches).is_some())
            {
                ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
            let t = t_of(pos.x);
            resp.clone().on_hover_text_at_pointer(fmt_time(t));
        }

        if resp.drag_started()
            // what's grabbed is decided where the button went down; a quick drag can be well past
            // a section edge / stitch marker by the time it counts as a drag
            && let Some(pos) = ui.input(|i| i.pointer.press_origin()).or_else(|| resp.interact_pointer_pos()) {
                if let Some((idx, is_start)) = edge_at(pos, self.sections.list()) {
                    self.sections.checkpoint();
                    self.sections.selected = Some(idx);
                    self.drag = Some(Drag::Edge { idx, is_start });
                } else if let Some(i) = stitch_at(pos, &self.timeline.stitches) {
                    self.drag = Some(Drag::Stitch(i));
                } else {
                    self.drag = Some(Drag::Scrub);
                    if let Some(p) = self.player.as_mut() {
                        self.was_playing_before_scrub = !p.paused;
                        p.pause();
                    }
                }
            }
        if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos() {
                let t = t_of(pos.x);
                match self.drag {
                    Some(Drag::Edge { idx, is_start }) => {
                        self.sections.set_edge(idx, is_start, t, dur);
                        let s = self.sections.list()[idx];
                        if let Some(p) = self.player.as_mut() {
                            p.seek(if is_start { s.start } else { s.end });
                        }
                    }
                    Some(Drag::Scrub) => {
                        if let Some(p) = self.player.as_mut() {
                            p.seek(t);
                        }
                    }
                    Some(Drag::Stitch(i)) => {
                        // within the overlap; snap to the later clip's keyframes (seamless fast
                        // export) unless Shift is held
                        let (lo, hi) = self.timeline.stitch_range(i);
                        let mut s = t.clamp(lo, hi);
                        let shift = ui.input(|inp| inp.modifiers.shift);
                        let next = &self.timeline.clips[i + 1];
                        if !shift && let Some(kfs) = &next.src.keyframes {
                            let snap = 6.0 * dur / track.width().max(1.0) as f64;
                            if let Some(k) = kfs
                                .iter()
                                .map(|k| k + next.offset)
                                .filter(|k| *k >= lo && *k <= hi)
                                .min_by(|a, b| (a - s).abs().total_cmp(&(b - s).abs()))
                                && (k - s).abs() <= snap
                            {
                                s = k;
                            }
                        }
                        self.timeline.stitches[i] = s;
                    }
                    None => {}
                }
            }
        if resp.drag_stopped() {
            if matches!(self.drag, Some(Drag::Scrub)) && self.was_playing_before_scrub
                && let Some(p) = self.player.as_mut() {
                    p.toggle_pause();
                }
            if let Some(Drag::Stitch(i)) = self.drag {
                // playback switches clips at the new point
                let ctx = ui.ctx().clone();
                self.timeline_changed(&ctx, true);
                self.set_status(format!("stitch {} at {}", i + 1, fmt_time(self.timeline.stitches[i])), Color32::GRAY);
                if self.compare.as_ref().is_some_and(|c| c.join == i) {
                    self.request_compare(&ctx, i);
                }
            }
            self.drag = None;
        }
        if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos() {
                let t = t_of(pos.x);
                self.sections.selected = self.sections.index_at(t);
                if let Some(p) = self.player.as_mut() {
                    p.seek(t);
                }
            }
        if resp.double_clicked() {
            // double-click a section: jump to its start
            if let Some(i) = self.sections.selected {
                let s = self.sections.list()[i];
                if let Some(p) = self.player.as_mut() {
                    p.seek(s.start);
                }
            }
        }
    }

    /// Controls row. When the window is too narrow for everything on one line, the export /
    /// settings group moves to a second line instead of being drawn over the left group.
    fn controls(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (prev_left, prev_right) = self.controls_width;
        let two_rows = prev_left + prev_right + 24.0 > ui.available_width();
        let rtl = egui::Layout::right_to_left(egui::Align::Center);
        let mut left_w = prev_left;
        let mut right_w = prev_right;
        ui.horizontal(|ui| {
            left_w = ui.horizontal(|ui| self.controls_left(ui, ctx)).response.rect.width();
            if !two_rows {
                ui.with_layout(rtl, |ui| {
                    right_w = ui.horizontal(|ui| self.controls_right(ui)).response.rect.width();
                });
            }
        });
        if two_rows {
            ui.with_layout(rtl, |ui| {
                right_w = ui.horizontal(|ui| self.controls_right(ui)).response.rect.width();
            });
        }
        if (left_w, right_w) != self.controls_width {
            self.controls_width = (left_w, right_w);
            ctx.request_repaint();
        }
    }

    fn controls_left(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let loaded = self.player.as_ref().is_some_and(|p| p.loaded);
        if ui.button("Open").on_hover_text("Ctrl+O").clicked() {
            self.open_dialog(ctx);
        }
        ui.separator();
        ui.add_enabled_ui(loaded, |ui| {
            if let Some(p) = self.player.as_mut() {
                if ui.button("|<").on_hover_text("previous frame  ( , )").clicked() {
                    p.frame_step(false);
                }
                let label = if p.paused { "Play" } else { "Pause" };
                if ui.button(label).on_hover_text("play / pause  (Space)").clicked() {
                    p.toggle_pause();
                }
                if ui.button(">|").on_hover_text("next frame  ( . )").clicked() {
                    p.frame_step(true);
                }
                ui.monospace(format!("{} / {}", fmt_time(p.time), fmt_time(p.duration)));
            }
            ui.separator();
            let t = self.player.as_ref().map(|p| p.time).unwrap_or(0.0);
            if ui.button("In").on_hover_text("mark in  (I)").clicked() {
                self.sections.mark_in(t);
            }
            if ui.button("Out").on_hover_text("mark out  (O)").clicked() && !self.sections.mark_out(t) {
                self.set_status("section too short", C_ERR);
            }
            let can_del = self.sections.selected.is_some();
            if ui.add_enabled(can_del, egui::Button::new("Remove")).on_hover_text("remove selected section  (Del)").clicked()
                && let Some(i) = self.sections.selected {
                    self.sections.remove(i);
                }
            if ui.add_enabled(!self.sections.is_empty(), egui::Button::new("Clear")).on_hover_text("remove all sections (undo with Ctrl+Z)").clicked() {
                self.sections.clear_sections();
            }
            ui.separator();
            let n = self.sections.list().len();
            ui.monospace(format!("{n} section{} · {}", if n == 1 { "" } else { "s" }, fmt_time(self.sections.total_len())));
            ui.separator();
            self.audio_menu(ui);
        });
    }

    /// Always laid out right-to-left, so items are listed from the right edge inwards.
    fn controls_right(&mut self, ui: &mut egui::Ui) {
        let loaded = self.player.as_ref().is_some_and(|p| p.loaded);
        if ui.selectable_label(self.show_settings, "Settings").clicked() {
            self.show_settings = !self.show_settings;
        }
        ui.separator();
        if let Some(ex) = &self.exporting {
            if ui.button("Cancel").on_hover_text("Esc").clicked() {
                ex.cancel.store(true, Ordering::Relaxed);
            }
            ui.add(egui::ProgressBar::new(ex.frac).desired_width(180.0).text(format!("{} {:.0}%", ex.stage, ex.frac * 100.0)));
        } else {
            let enabled = loaded && !self.sections.is_empty() && self.info.is_some();
            let mode = self.settings.cut_mode;
            let forced = self.info.as_ref().is_some_and(|i| {
                matches!(mode, CutMode::Fast | CutMode::Smart) && export::effective_mode(mode, i, &self.effects) != mode
            }) && !self.effects.is_empty();
            let label = match mode {
                CutMode::FitSize => format!("Export (≤ {} MB)", fmt_mb(self.settings.target_mb)),
                m if forced => format!("Export ({} → re-encode)", m.short()),
                m => format!("Export ({})", m.short()),
            };
            let btn = egui::Button::new(label);
            if ui.add_enabled(enabled, btn).on_hover_text("join all sections into one file  (E)").clicked() {
                self.start_export();
            }
        }
    }

    fn audio_menu(&mut self, ui: &mut egui::Ui) {
        let Some(info) = &self.info else { return };
        let total = info.audio.len();
        if total == 0 {
            ui.weak("no audio");
            return;
        }
        let kept = self.audio_keep.iter().filter(|k| **k).count();
        let title = match kept {
            0 => "Audio: removed".to_string(),
            k if k == total => format!("Audio: all {total}"),
            k => format!("Audio: {k}/{total}"),
        };
        let labels: Vec<String> = info.audio.iter().map(|a| a.label()).collect();
        let mut listen_changed = false;
        let config = egui::containers::menu::MenuConfig::new()
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside);
        egui::containers::menu::MenuButton::new(title).config(config).ui(ui, |ui| {
            ui.label("Tracks to keep in the export");
            egui::Grid::new("audio_tracks").num_columns(2).show(ui, |ui| {
                for (i, label) in labels.iter().enumerate() {
                    ui.checkbox(&mut self.audio_keep[i], format!("{}: {label}", i + 1));
                    if ui.selectable_label(self.audio_listen == Some(i), "listen").on_hover_text("play this track").clicked() {
                        self.audio_listen = Some(i);
                        listen_changed = true;
                    }
                    ui.end_row();
                }
            });
            ui.horizontal(|ui| {
                if ui.button("Keep all").clicked() {
                    self.audio_keep.iter_mut().for_each(|k| *k = true);
                }
                if ui.button("Remove all").on_hover_text("export without any audio").clicked() {
                    self.audio_keep.iter_mut().for_each(|k| *k = false);
                }
            });
        });
        if listen_changed && let (Some(p), Some(i)) = (&self.player, self.audio_listen) {
            p.set_audio_track(Some(i));
        }
    }

    fn kept_audio(&self) -> Vec<usize> {
        self.audio_keep.iter().enumerate().filter(|(_, k)| **k).map(|(i, _)| i).collect()
    }

    fn fit_size_settings(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Target size");
            ui.add(egui::DragValue::new(&mut self.settings.target_mb).range(0.5..=4000.0).speed(0.1).max_decimals(1).suffix(" MB"));
        });
        ui.horizontal_wrapped(|ui| {
            for mb in [8.0, 10.0, 25.0, 50.0, 100.0, 500.0] {
                if ui.selectable_label((self.settings.target_mb - mb).abs() < 0.01, format!("{mb:.0}")).clicked() {
                    self.settings.target_mb = mb;
                }
            }
        });
        ui.checkbox(&mut self.settings.allow_downscale, "Lower resolution / frame rate if needed")
            .on_hover_text("When the bitrate would be too low for the source resolution, step down (e.g. 1080p60 → 720p30) for a cleaner picture");
        ui.checkbox(&mut self.settings.unrestricted, "Lift all limits")
            .on_hover_text("Keep lowering resolution, frame rate, bitrate and audio quality until the size fits. Can look very rough; only fails when the size is truly impossible.");
        ui.checkbox(&mut self.settings.crunch_audio, "Crunch audio")
            .on_hover_text("Squeeze each audio track to ~10 kbit/s mono 16 kHz so the video gets the bits. Sounds thin and muffled.");
        ui.checkbox(&mut self.settings.keep_closest, "Keep closest result if over target")
            .on_hover_text("If the size can't be met, keep the smallest file produced (it will be over the target) instead of deleting it");
        ui.checkbox(&mut self.settings.drop_duplicates, "Drop repeated frames")
            .on_hover_text("Games that render below the recording frame rate leave runs of identical frames. Dropping them (variable frame rate output) puts the bitrate into the frames that change.");
        if let Some(info) = &self.info
            && info.has_video()
        {
            let line = match self.unique_fps {
                None => "This file: counting unique frames…".to_string(),
                Some(u) if u < info.fps * 0.9 => format!("This file: ~{u:.0} unique fps of {:.0}", info.fps),
                Some(_) => "This file: no repeated frames to drop".to_string(),
            };
            ui.label(egui::RichText::new(line).weak());
        }
        // live preview of what the export will do
        let plan = match &self.info {
            Some(info) if !self.sections.is_empty() => Some(export::plan_fit_ex(
                &export::info_after_effects(info, &self.effects),
                self.sections.total_len(),
                (self.settings.target_mb * 1e6) as u64,
                &self.kept_audio(),
                self.settings.allow_downscale,
                self.settings.unrestricted,
                self.settings.crunch_audio,
                if self.settings.drop_duplicates { self.unique_fps } else { None },
            )),
            _ => None,
        };
        match plan {
            Some(Ok(p)) => {
                ui.label(egui::RichText::new(p.describe()).monospace());
                if p.scaled || p.fps_changed {
                    ui.label(egui::RichText::new("(lowered to keep the picture clean at this bitrate)").weak());
                }
            }
            Some(Err(e)) => {
                ui.colored_label(C_ERR, e);
            }
            None => {
                ui.label(egui::RichText::new("mark sections to see the bitrate plan").weak());
            }
        }
        ui.label(egui::RichText::new("1 MB = 1,000,000 bytes, so it also fits limits that mean MiB.").weak());
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let before = format!("{:?}", self.settings);
        ui.heading("Settings");
        ui.separator();

        ui.label("Cut mode");
        egui::ComboBox::from_id_salt("cut_mode")
            .width(ui.available_width())
            .selected_text(self.settings.cut_mode.label())
            .show_ui(ui, |ui| {
                for m in CutMode::ALL {
                    ui.selectable_value(&mut self.settings.cut_mode, m, m.label());
                }
            });
        let note = match self.settings.cut_mode {
            CutMode::Fast => "No re-encoding, near-instant. Each section starts on the keyframe before your in point (shaded on the timeline).",
            CutMode::Smart => "Re-encodes only from each in point to the next keyframe and copies the rest. Close to exact and still quick. Audio is re-encoded.",
            CutMode::Accurate => "Re-encodes everything to H.264. Frame exact, slowest.",
            CutMode::FitSize => "Two-pass re-encode to H.264 + AAC MP4 at the highest bitrate that fits the target. Frame exact; takes about twice as long as Accurate.",
        };
        ui.add(egui::Label::new(egui::RichText::new(note).weak()).wrap());
        if let Some(kfs) = &self.keyframes
            && kfs.len() > 1
            && matches!(self.settings.cut_mode, CutMode::Fast | CutMode::Smart)
        {
            let avg = (kfs[kfs.len() - 1] - kfs[0]) / (kfs.len() - 1) as f64;
            ui.label(egui::RichText::new(format!("This file: keyframe every ~{avg:.1}s")).weak());
        }
        if let Some(info) = &self.info
            && self.settings.cut_mode == CutMode::Smart
            && export::effective_mode(CutMode::Smart, info, &crate::effects::Effects::default()) != CutMode::Smart
        {
            ui.colored_label(C_ERR, egui::RichText::new("Smart mode isn't supported for this codec; will use Accurate."));
        }
        if self.settings.cut_mode == CutMode::FitSize {
            self.fit_size_settings(ui);
        }

        ui.add_space(8.0);
        ui.label("Re-encode quality");
        if self.settings.cut_mode != CutMode::FitSize {
            // fit-size picks its own bitrate
            ui.add(egui::Slider::new(&mut self.settings.crf, 14..=32).text("CRF (lower = better)"));
        }
        egui::ComboBox::from_label("preset")
            .selected_text(self.settings.preset.clone())
            .show_ui(ui, |ui| {
                for p in PRESETS {
                    ui.selectable_value(&mut self.settings.preset, p.to_string(), p);
                }
            });

        ui.add_space(8.0);
        ui.label("Stitching");
        ui.checkbox(&mut self.settings.stitch_clips, "Stitch clips")
            .on_hover_text("Opening or dropping more files adds them to one timeline instead of replacing the current video");
        ui.add_enabled_ui(self.settings.stitch_clips, |ui| {
            ui.checkbox(&mut self.settings.auto_align, "Auto-align overlapping clips")
                .on_hover_text("Find where overlapping clips (e.g. replays saved a few seconds apart) line up, to the frame. Clips that don't overlap go back to back.");
        });

        ui.add_space(8.0);
        ui.label("Output folder (empty = next to source)");
        ui.text_edit_singleline(&mut self.settings.output_dir);
        ui.horizontal(|ui| {
            ui.label("Filename suffix");
            ui.add(egui::TextEdit::singleline(&mut self.settings.suffix).desired_width(80.0));
        });
        ui.checkbox(&mut self.settings.strip_markers, "Strip chapter markers from output")
            .on_hover_text("Remove chapter markers from the exported file (all cut modes)");
        ui.checkbox(&mut self.settings.copy_to_clipboard, "Copy file to clipboard after export");

        ui.add_space(8.0);
        ui.label("Playback");
        if ui.checkbox(&mut self.settings.hwdec, "Hardware decoding").changed()
            && let Some(p) = self.player.as_mut() {
                p.set_hwdec(self.settings.hwdec);
            }
        if ui.add(egui::Slider::new(&mut self.settings.volume, 0.0..=100.0).text("volume")).changed()
            && let Some(p) = &self.player {
                p.set_volume(self.settings.volume);
            }

        ui.add_space(8.0);
        egui::CollapsingHeader::new("Shortcuts").default_open(false).show(ui, |ui| {
            egui::Grid::new("keys").striped(true).show(ui, |ui| {
                for (k, d) in [
                    ("Space", "play / pause"),
                    ("← / →", "seek 1s (Shift: 5s)"),
                    (", / .", "previous / next frame"),
                    ("Home / End", "start / end"),
                    ("I", "mark in"),
                    ("O", "mark out (adds section)"),
                    ("Del", "remove selected section"),
                    ("E", "export"),
                    ("Esc", "cancel in point / export"),
                    ("Ctrl+Z / Ctrl+Y", "undo / redo"),
                    ("Ctrl+O", "open file"),
                ] {
                    ui.monospace(k);
                    ui.label(d);
                    ui.end_row();
                }
            });
            ui.label(egui::RichText::new("Drag section edges on the timeline to adjust them.").weak());
        });

        if format!("{:?}", self.settings) != before {
            self.settings.save();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(p) = self.player.as_mut() {
            p.poll();
        }
        self.poll_background(&ctx);
        // after a timeline reload, return to where we were once it's playable
        if let Some(t) = self.pending_seek
            && let Some(p) = self.player.as_mut()
            && p.loaded
            && p.duration > 0.0
        {
            p.seek(t.min(p.duration));
            self.pending_seek = None;
        }

        let mut dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        if let Some(dt) = &self.drop_target {
            while let Some(p) = dt.poll() {
                dropped.push(p);
            }
        }
        if !dropped.is_empty() {
            self.open_paths(&ctx, dropped);
        }
        let drag_hover = self.drop_target.as_ref().is_some_and(|d| d.hovering())
            || ctx.input(|i| !i.raw.hovered_files.is_empty());
        self.handle_keys(&ctx);

        egui::Panel::bottom("status")
            .exact_size(22.0)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.colored_label(self.status_color, egui::RichText::new(&self.status).monospace());
                });
            });
        egui::Panel::bottom("controls").show(ui, |ui| {
            ui.add_space(4.0);
            self.timeline(ui);
            ui.add_space(2.0);
            self.controls(ui, &ctx);
            if self.timeline.len() > 1 || (self.settings.stitch_clips && !self.timeline.is_empty()) {
                self.clips_row(ui, &ctx);
            }
            let has_video = self.info.as_ref().is_some_and(|i| i.has_video());
            let (w, h) = self.info.as_ref().map(|i| (i.width, i.height)).unwrap_or((0, 0));
            self.fx.row(ui, &mut self.effects, has_video && self.player.as_ref().is_some_and(|p| p.loaded), w, h);
            ui.add_space(2.0);
        });
        self.compare_window(&ctx);
        if self.show_settings {
            egui::Panel::right("settings").default_size(300.0).resizable(true).show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.settings_panel(ui));
            });
        }
        egui::CentralPanel::no_frame().show(ui, |ui| {
            let rect = ui.max_rect();
            ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
            match (&self.player, &self.player_err) {
                (_, Some(err)) => {
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, err, egui::FontId::proportional(16.0), C_ERR);
                }
                (Some(p), None) if self.file.is_some() => p.paint(ui, rect),
                _ if drag_hover => {}
                _ => {
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "drop a video here  ·  Ctrl+O to open", egui::FontId::proportional(18.0), Color32::from_gray(110));
                }
            }
            if drag_hover {
                ui.painter().rect_filled(rect, 0.0, Color32::from_black_alpha(170));
                ui.painter().rect_stroke(rect.shrink(12.0), 6.0, Stroke::new(3.0, C_SECTION_SEL), egui::StrokeKind::Inside);
                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "drop to open", egui::FontId::proportional(28.0), Color32::WHITE);
            }
            // effects overlay; while an effect tool is active the pointer edits regions instead
            let mut used = false;
            if !drag_hover
                && self.file.is_some()
                && let Some(info) = self.info.as_ref().filter(|i| i.has_video())
            {
                let (w, h) = (info.width, info.height);
                used = self.fx.overlay(ui, rect, &mut self.effects, w, h);
            }
            // clicking the video toggles playback
            if !used {
                let resp = ui.allocate_rect(rect, Sense::click());
                if resp.clicked() && let Some(p) = self.player.as_mut() && p.loaded {
                    p.toggle_pause();
                }
            }
        });
        if let (Some(p), Some(info)) = (self.player.as_mut(), self.info.as_ref())
            && p.loaded
            && info.has_video()
        {
            self.fx.sync_preview(p, &self.effects, info.width, info.height);
        }

        let playing = self.player.as_ref().is_some_and(|p| !p.paused);
        if playing || self.exporting.is_some() || self.load_rx.is_some() && self.keyframes.is_none() {
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        if let Some(ex) = &self.exporting {
            ex.cancel.store(true, Ordering::Relaxed);
            // the worker deletes the partial file when it notices the cancel
            let _ = &ex.output;
        }
        if let Some(p) = &self.player {
            p.shutdown(gl);
        }
        self.settings.save();
    }
}

fn style(ctx: &egui::Context) {
    ctx.set_visuals(egui::Visuals::dark());
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = Vec2::new(6.0, 4.0);
        s.spacing.button_padding = Vec2::new(8.0, 3.0);
        s.visuals.panel_fill = Color32::from_rgb(28, 29, 33);
        s.visuals.window_fill = Color32::from_rgb(28, 29, 33);
    });
}

fn fmt_mb(mb: f64) -> String {
    if (mb - mb.round()).abs() < 0.05 { format!("{mb:.0}") } else { format!("{mb:.1}") }
}

pub fn fmt_time(t: f64) -> String {
    let t = t.max(0.0);
    let ms = (t * 1000.0).round() as u64;
    let (m, s, ms) = (ms / 60_000, (ms / 1000) % 60, ms % 1000);
    format!("{m}:{s:02}.{ms:03}")
}

fn fmt_ruler(t: f64, step: f64) -> String {
    let m = (t / 60.0).floor() as u64;
    let s = t - m as f64 * 60.0;
    if step < 1.0 { format!("{m}:{s:04.1}") } else { format!("{m}:{:02}", s.round() as u64) }
}

/// Decimal units (1 MB = 1,000,000 bytes), matching the fit-size target.
fn human_size(b: u64) -> String {
    let b = b as f64;
    if b >= 1e9 {
        format!("{:.2} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.2} MB", b / 1e6)
    } else {
        format!("{:.0} KB", b / 1e3)
    }
}
