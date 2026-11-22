//! libmpv playback, rendered into an offscreen GL framebuffer and blitted into the egui window.

use eframe::egui;
use eframe::egui_glow;
use eframe::glow::{self, HasContext};
use libmpv2::Mpv;
use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

type ProcAddr = Arc<dyn Fn(&CStr) -> *const c_void + Send + Sync>;

fn get_proc_address(ctx: &ProcAddr, name: &str) -> *mut c_void {
    match CString::new(name) {
        Ok(c) => ctx(&c) as *mut c_void,
        Err(_) => std::ptr::null_mut(),
    }
}

struct Fbo {
    fbo: glow::Framebuffer,
    tex: glow::Texture,
    w: i32,
    h: i32,
}

struct RenderState {
    ctx: Option<RenderContext<'static>>,
    fbo: Option<Fbo>,
}

// The render context is only ever touched on the GL thread (inside paint callbacks / on_exit);
// the mutex just satisfies egui's Send + Sync callback bound.
unsafe impl Send for RenderState {}

pub struct Player {
    mpv: &'static Mpv,
    render: Arc<Mutex<RenderState>>,
    pub time: f64,
    pub duration: f64,
    pub paused: bool,
    pub loaded: bool,
    pub fps: f64,
    /// Last requested seek. mpv keeps reporting the old time-pos for a few frames after a seek,
    /// so until it arrives we report the target; otherwise quick key presses stack on stale times.
    seek_target: Option<(f64, Instant)>,
    /// user's hardware decoding choice
    hwdec: bool,
    /// a video filter is active (needs decoded frames in system memory)
    filtering: bool,
}

impl Player {
    pub fn new(cc: &eframe::CreationContext<'_>, hwdec: bool, volume: f64) -> Result<Self, String> {
        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", "libmpv")?;
            init.set_property("hwdec", if hwdec { "auto-safe" } else { "no" })?;
            init.set_property("keep-open", "always")?;
            init.set_property("idle", "yes")?;
            init.set_property("hr-seek", "yes")?;
            init.set_property("hr-seek-framedrop", "no")?;
            init.set_property("input-default-bindings", "no")?;
            init.set_property("input-vo-keyboard", "no")?;
            init.set_property("osc", "no")?;
            init.set_property("terminal", "no")?;
            init.set_property("config", "no")?;
            init.set_property("volume", volume)?;
            Ok(())
        })
        .map_err(|e| format!("mpv init failed: {e}"))?;
        let _ = mpv.disable_deprecated_events();
        // lives for the whole program; RenderContext borrows it
        let mpv: &'static Mpv = Box::leak(Box::new(mpv));

        let proc_addr: ProcAddr = cc
            .get_proc_address
            .clone()
            .ok_or("no OpenGL context (glow backend required)")?;
        let mut ctx = mpv
            .create_render_context(vec![
                RenderParam::ApiType(RenderParamApiType::OpenGl),
                RenderParam::InitParams(OpenGLInitParams { get_proc_address, ctx: proc_addr }),
            ])
            .map_err(|e| format!("mpv render context failed: {e}"))?;
        let egui_ctx = cc.egui_ctx.clone();
        ctx.set_update_callback(move || egui_ctx.request_repaint());

        Ok(Self {
            mpv,
            render: Arc::new(Mutex::new(RenderState { ctx: Some(ctx), fbo: None })),
            time: 0.0,
            duration: 0.0,
            paused: true,
            loaded: false,
            fps: 0.0,
            seek_target: None,
            hwdec,
            filtering: false,
        })
    }

    pub fn load(&mut self, path: &Path) -> Result<(), String> {
        self.load_url(&path.to_string_lossy())
    }

    /// Load a file path or mpv URL (e.g. an `edl://` timeline of several clips).
    pub fn load_url(&mut self, p: &str) -> Result<(), String> {
        self.loaded = false;
        self.seek_target = None;
        self.time = 0.0;
        self.duration = 0.0;
        self.mpv.set_property("pause", true).ok();
        self.mpv.command("loadfile", &[p, "replace"]).map_err(|e| format!("mpv loadfile: {e}"))
    }

    /// Poll playback state; call once per frame.
    pub fn poll(&mut self) {
        // drain events so mpv's queue never fills up
        while let Some(ev) = self.mpv.wait_event(0.0) {
            if let Ok(libmpv2::events::Event::FileLoaded) = ev {
                self.loaded = true;
            }
        }
        if let Ok(d) = self.mpv.get_property::<f64>("duration") {
            self.duration = d;
            self.loaded = true;
        }
        self.paused = self.mpv.get_property::<bool>("pause").unwrap_or(true);
        if let Ok(t) = self.mpv.get_property::<f64>("time-pos") {
            match self.seek_target {
                Some((target, at)) => {
                    let seeking = self.mpv.get_property::<bool>("seeking").unwrap_or(false);
                    let age = at.elapsed().as_secs_f64();
                    let arrived = !seeking && (t - target).abs() < 0.1;
                    let playing_on = !seeking && !self.paused && age > 0.3;
                    if arrived || playing_on || age > 1.5 {
                        self.seek_target = None;
                        self.time = t;
                    } else {
                        self.time = target;
                    }
                }
                None => self.time = t,
            }
        }
        if let Ok(f) = self.mpv.get_property::<f64>("container-fps") {
            self.fps = f;
        }
    }

    pub fn frame_len(&self) -> f64 {
        if self.fps > 1.0 { 1.0 / self.fps } else { 1.0 / 30.0 }
    }

    pub fn toggle_pause(&mut self) {
        // restart from the beginning when paused at the very end
        if self.paused && self.duration > 0.0 && self.time >= self.duration - self.frame_len() * 1.5 {
            self.seek(0.0);
        }
        let _ = self.mpv.set_property("pause", !self.paused);
        self.paused = !self.paused;
    }

    pub fn pause(&mut self) {
        let _ = self.mpv.set_property("pause", true);
        self.paused = true;
    }

    pub fn seek(&mut self, t: f64) {
        let t = t.clamp(0.0, self.duration.max(0.0));
        let _ = self.mpv.command("seek", &[&format!("{t:.6}"), "absolute+exact"]);
        self.time = t;
        self.seek_target = Some((t, Instant::now()));
    }

    pub fn seek_relative(&mut self, dt: f64) {
        self.seek(self.time + dt);
    }

    pub fn frame_step(&mut self, forward: bool) {
        let _ = self.mpv.command(if forward { "frame-step" } else { "frame-back-step" }, &[]);
        self.paused = true;
    }

    pub fn set_volume(&self, v: f64) {
        let _ = self.mpv.set_property("volume", v);
    }

    /// Play audio track `idx` (0-based among audio tracks), or mute with `None`.
    pub fn set_audio_track(&self, idx: Option<usize>) {
        let _ = match idx {
            Some(i) => self.mpv.set_property("aid", (i + 1) as i64),
            None => self.mpv.set_property("aid", "no"),
        };
    }

    /// Apply an ffmpeg filter graph (with `[in]` / `[out]` labels) to playback, or clear it.
    pub fn set_video_filter(&mut self, graph: Option<&str>) {
        let vf = match graph {
            // %N% length-prefix quoting so the graph's own [ ] , : = need no escaping
            Some(g) => format!("lavfi=graph=%{}%{}", g.len(), g),
            None => String::new(),
        };
        // ffmpeg filters can't run on frames that stay on the GPU: use the copy-back decoder modes
        self.filtering = graph.is_some();
        self.apply_hwdec();
        let _ = self.mpv.set_property("vf", vf);
        // while paused mpv keeps showing the old frame; re-seek to redraw it through the new filter
        if self.paused && self.loaded {
            let t = self.time;
            let _ = self.mpv.command("seek", &[&format!("{t:.6}"), "absolute+exact"]);
        }
    }

    pub fn set_hwdec(&mut self, on: bool) {
        self.hwdec = on;
        self.apply_hwdec();
    }

    fn apply_hwdec(&self) {
        let mode = match (self.hwdec, self.filtering) {
            (false, _) => "no",
            (true, false) => "auto-safe",
            (true, true) => "auto-copy-safe",
        };
        let _ = self.mpv.set_property("hwdec", mode);
    }

    /// Paint the current video frame into `rect`.
    pub fn paint(&self, ui: &mut egui::Ui, rect: egui::Rect) {
        let render = self.render.clone();
        let cb = egui_glow::CallbackFn::new(move |info, painter| {
            let gl = painter.gl();
            let vp = info.viewport_in_pixels();
            let (w, h) = (vp.width_px.max(1), vp.height_px.max(1));
            let Ok(mut st) = render.lock() else { return };
            if st.ctx.is_none() {
                return;
            }
            unsafe {
                // (re)create the offscreen target when the size changes
                if st.fbo.as_ref().map(|f| (f.w, f.h)) != Some((w, h)) {
                    if let Some(old) = st.fbo.take() {
                        gl.delete_framebuffer(old.fbo);
                        gl.delete_texture(old.tex);
                    }
                    let tex = gl.create_texture().expect("texture");
                    gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                    gl.tex_image_2d(
                        glow::TEXTURE_2D, 0, glow::RGBA8 as i32, w, h, 0, glow::RGBA,
                        glow::UNSIGNED_BYTE, glow::PixelUnpackData::Slice(None),
                    );
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
                    gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
                    gl.bind_texture(glow::TEXTURE_2D, None);
                    let fbo = gl.create_framebuffer().expect("framebuffer");
                    gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fbo));
                    gl.framebuffer_texture_2d(
                        glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::TEXTURE_2D, Some(tex), 0,
                    );
                    st.fbo = Some(Fbo { fbo, tex, w, h });
                }
                let fbo = st.fbo.as_ref().unwrap().fbo;
                gl.disable(glow::SCISSOR_TEST);
                let _ = st.ctx.as_ref().unwrap().render::<ProcAddr>(fbo.0.get() as i32, w, h, true);

                let target = painter.intermediate_fbo();
                gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
                gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, target);
                gl.blit_framebuffer(
                    0, 0, w, h,
                    vp.left_px, vp.from_bottom_px, vp.left_px + w, vp.from_bottom_px + h,
                    glow::COLOR_BUFFER_BIT, glow::NEAREST,
                );
                gl.bind_framebuffer(glow::FRAMEBUFFER, target);
            }
        });
        ui.painter().add(egui::PaintCallback { rect, callback: Arc::new(cb) });
    }

    /// Free GL resources while the context is still alive.
    pub fn shutdown(&self, gl: Option<&glow::Context>) {
        if let Ok(mut st) = self.render.lock() {
            st.ctx = None;
            if let (Some(f), Some(gl)) = (st.fbo.take(), gl) {
                unsafe {
                    gl.delete_framebuffer(f.fbo);
                    gl.delete_texture(f.tex);
                }
            }
        }
        let _ = self.mpv.command("stop", &[]);
    }
}
