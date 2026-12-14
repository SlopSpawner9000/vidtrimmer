//! Export: join all marked sections into one file with ffmpeg.

use crate::effects::Effects;
use crate::probe::{self, MediaInfo};
use crate::settings::{CutMode, Settings};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use crate::sys;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};

pub enum Msg {
    Progress { frac: f32, stage: String },
    Done(Result<PathBuf, String>),
}

/// One input file.
#[derive(Clone, Debug)]
pub struct Source {
    pub path: PathBuf,
    pub info: MediaInfo,
    /// Needed for fast/smart; probed on demand if missing.
    pub keyframes: Option<Vec<f64>>,
    /// Measured frames per second that actually change; probed on demand when needed.
    pub unique_fps: Option<f64>,
}

/// A stretch of one source, in that file's own time. Parts are joined in order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub src: usize,
    pub start: f64,
    pub end: f64,
}

impl Part {
    pub fn len(&self) -> f64 {
        self.end - self.start
    }
}

#[derive(Clone)]
pub struct Job {
    /// input files; the first one sets the output format (all must share codec / size / tracks)
    pub sources: Vec<Source>,
    pub parts: Vec<Part>,
    pub output: PathBuf,
    pub mode: CutMode,
    pub crf: u8,
    pub preset: String,
    /// Source audio track indices (0-based among audio streams) to keep, in output order.
    /// Empty = export without audio.
    pub audio_tracks: Vec<usize>,
    /// Fit-size mode target, bytes.
    pub target_bytes: u64,
    /// Fit-size mode: allow lowering resolution / frame rate.
    pub allow_downscale: bool,
    /// Fit-size mode: lift all quality floors (resolution, frame rate, bitrate, audio) to hit the size.
    pub unrestricted: bool,
    /// Fit-size mode: crunch audio to tiny mono.
    pub crunch_audio: bool,
    /// Fit-size mode: keep the closest result when the target can't be met.
    pub keep_closest: bool,
    /// Fit-size mode: drop repeated frames.
    pub drop_duplicates: bool,
    /// Remove chapter markers from the exported file (all modes).
    pub strip_markers: bool,
    /// Boxes, blurs and crop over the whole export.
    pub effects: Effects,
}

impl Job {
    /// Format reference (codec, frame rate, tracks, size): the first source.
    fn info(&self) -> &MediaInfo {
        &self.sources[0].info
    }

    fn path(&self, part: &Part) -> String {
        p(&self.sources[part.src].path)
    }

    fn total(&self) -> f64 {
        self.parts.iter().map(Part::len).sum()
    }

    /// Unique frame rate over everything exported (weighted by part length), if measured.
    fn unique_fps(&self) -> Option<f64> {
        let total = self.total();
        if total <= 0.0 {
            return None;
        }
        let mut acc = 0.0;
        for part in &self.parts {
            acc += self.sources[part.src].unique_fps? * part.len();
        }
        Some(acc / total)
    }
}

/// `-c:a:N <codec> -b:a:N <rate>` for output audio stream `out_idx`.
fn audio_stream_args(info: &MediaInfo, src_idx: usize, out_idx: usize, ext: &str) -> Vec<String> {
    let track = &info.audio[src_idx];
    let mut a = audio_args(&track.codec, ext);
    a[0] = format!("-c:a:{out_idx}");
    a[2] = format!("-b:a:{out_idx}");
    // filtered audio loses its stream tags; carry title/language over
    if let Some(t) = &track.title {
        a.extend([format!("-metadata:s:a:{out_idx}"), format!("title={t}")]);
    }
    if let Some(l) = &track.language {
        a.extend([format!("-metadata:s:a:{out_idx}"), format!("language={l}")]);
    }
    a
}

/// Clips joined into one export must be the same kind of video.
pub fn check_compatible(sources: &[Source]) -> Result<(), String> {
    let Some(first) = sources.first() else { return Ok(()) };
    let a = &first.info;
    for src in &sources[1..] {
        let b = &src.info;
        let name = src.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if a.has_video() != b.has_video() || a.vcodec != b.vcodec || (a.width, a.height) != (b.width, b.height) {
            return Err(format!("{name} differs from the first clip (codec or resolution); clips must match to be stitched"));
        }
        if a.audio.len() != b.audio.len() {
            return Err(format!("{name} has {} audio tracks, the first clip has {}", b.audio.len(), a.audio.len()));
        }
    }
    Ok(())
}

/// Pick a free output path: `<dir>/<stem><suffix>.<ext>`, then `<suffix>2`, `<suffix>3`, ...
pub fn output_path(input: &Path, settings: &Settings, mode: CutMode, info: &MediaInfo, effects: &Effects) -> PathBuf {
    let dir = if settings.output_dir.trim().is_empty() {
        input.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        PathBuf::from(settings.output_dir.trim())
    };
    let stem = input.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or("clip".into());
    let ext = output_ext(input, effective_mode(mode, info, effects));
    let suffix = if settings.suffix.is_empty() { "_cut" } else { settings.suffix.as_str() };
    for n in 1.. {
        let name = if n == 1 {
            format!("{stem}{suffix}.{ext}")
        } else {
            format!("{stem}{suffix}{n}.{ext}")
        };
        let p = dir.join(name);
        if !p.exists() && p != input {
            return p;
        }
    }
    unreachable!()
}

fn src_ext(input: &Path) -> String {
    input.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

fn output_ext(input: &Path, mode: CutMode) -> String {
    let ext = src_ext(input);
    match mode {
        // re-encoded output is h264 + aac/opus: keep containers that can hold that
        // H.264 + AAC in MP4: plays everywhere, including chat app embeds
        CutMode::FitSize => "mp4".into(),
        CutMode::Accurate => match ext.as_str() {
            "mp4" | "mov" | "mkv" | "m4v" => ext,
            _ => "mp4".into(),
        },
        _ if ext.is_empty() => "mkv".into(),
        _ => ext,
    }
}

/// Smart mode needs an encoder that matches the source video codec.
fn smart_encoder(info: &MediaInfo) -> Option<(&'static str, &'static str)> {
    // (ffmpeg encoder, mp4 tag that allows in-band parameter sets)
    match info.vcodec.as_deref()? {
        "h264" => Some(("libx264", "avc3")),
        "hevc" if has_encoder("libx265") => Some(("libx265", "hev1")),
        _ => None,
    }
}

/// The mode an export will actually run in. Effects change every frame (they apply to the whole
/// video), so fast/smart can't copy anything and re-encode everything instead.
pub fn effective_mode(mode: CutMode, info: &MediaInfo, effects: &Effects) -> CutMode {
    match mode {
        CutMode::Fast | CutMode::Smart if info.has_video() && !effects.is_empty() => CutMode::Accurate,
        CutMode::Smart if info.has_video() && smart_encoder(info).is_none() => CutMode::Accurate,
        m => m,
    }
}

/// Media info as the encoder sees it after effects (crop changes the frame size).
pub fn info_after_effects(info: &MediaInfo, effects: &Effects) -> MediaInfo {
    let (w, h) = effects.output_size(info.width, info.height);
    let mut out = info.clone();
    if (w, h) != (info.width, info.height) && info.width > 0 && info.height > 0 {
        // the source bitrate cap scales with the remaining area
        out.video_kbps = info.video_kbps * (w as f64 * h as f64) / (info.width as f64 * info.height as f64);
        out.width = w;
        out.height = h;
    }
    out
}

fn has_encoder(name: &str) -> bool {
    static ENCODERS: OnceLock<String> = OnceLock::new();
    let list = ENCODERS.get_or_init(|| {
        sys::command("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    });
    list.lines().any(|l| l.split_whitespace().nth(1) == Some(name))
}

/// Audio encoder args for re-encoded audio, staying close to the source codec.
fn audio_args(acodec: &str, ext: &str) -> Vec<String> {
    let opus_ok = matches!(ext, "mp4" | "mkv" | "webm" | "mka" | "mov" | "m4v");
    if acodec == "opus" && opus_ok && has_encoder("libopus") {
        vec!["-c:a".into(), "libopus".into(), "-b:a".into(), "160k".into()]
    } else {
        vec!["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]
    }
}

/// `-t` value for a stream-copy cut of `len` seconds: stop half a frame early so the boundary frame
/// isn't included. With B-frames, copy cuts by decode time and overshoots by the reorder delay;
/// trimming that would drop referenced frames, so it's kept and measured instead (see `part_len`).
fn copy_len(len: f64, info: &MediaInfo) -> f64 {
    if !info.has_video() || info.fps <= 0.0 {
        return len;
    }
    (len - 0.5 / info.fps).max(0.5 / info.fps)
}

/// Timestamp of the first video packet in a file.
fn first_video_pts(path: &Path) -> Option<f64> {
    let out = sys::command("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time", "-read_intervals", "%+#1", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(|l| l.trim().trim_end_matches(',').parse::<f64>().ok())
}

/// Real length of a stream-copied video part, for the concat list.
fn part_len(path: &Path, nominal: f64, info: &MediaInfo) -> f64 {
    if info.reorder == 0 || info.fps <= 0.0 {
        // no overshoot: the nominal length is exact (and right for variable frame rate sources)
        return nominal;
    }
    sys::command("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-count_packets", "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .ok()
        // mpegts lists the stream once per program: take the first value
        .and_then(|o| String::from_utf8_lossy(&o.stdout).lines().find_map(|l| l.trim().parse::<f64>().ok()))
        .map(|n| n / info.fps)
        .unwrap_or(nominal)
}

/// Quarter of a frame. Re-encoded cuts are shifted back by this so a frame sitting exactly on a
/// cut point (with a few µs of timestamp jitter, common in screen recordings) is consistently
/// included at an in point and excluded at an out point.
/// Re-encoded stretches end this far before their end point: frames sit a whole frame apart,
/// so this still includes the last wanted frame while tolerating timestamp jitter (screen
/// recordings drift by a few hundredths of a frame) that a tighter margin let through.
fn half_frame(info: &MediaInfo) -> f64 {
    if info.fps > 0.0 { 0.5 / info.fps } else { 0.0 }
}

fn quarter_frame(info: &MediaInfo) -> f64 {
    if info.fps > 0.0 { 0.25 / info.fps } else { 0.0 }
}

fn ts(t: f64) -> String {
    format!("{:.6}", t.max(0.0))
}

struct Runner<'a> {
    tx: &'a Sender<Msg>,
    cancel: &'a AtomicBool,
    total_weight: f64,
    done_weight: f64,
}

impl Runner<'_> {
    /// Run one ffmpeg command; `weight` is this step's share of the progress bar, `dur` the expected
    /// output duration used to turn ffmpeg's out_time into a fraction.
    fn ffmpeg(&mut self, stage: &str, args: &[String], dur: f64, weight: f64) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let mut child = sys::command("ffmpeg")
            .args(["-hide_banner", "-nostdin", "-y", "-loglevel", "error", "-progress", "pipe:1", "-nostats"])
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("could not run ffmpeg: {e}"))?;

        let mut stderr = child.stderr.take().unwrap();
        let err_thread = std::thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });

        let stdout = BufReader::new(child.stdout.take().unwrap());
        for line in stdout.lines().map_while(Result::ok) {
            if self.cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("cancelled".into());
            }
            if let Some(us) = line.strip_prefix("out_time_us=").and_then(|v| v.trim().parse::<f64>().ok()) {
                let f = if dur > 0.0 { (us / 1e6 / dur).clamp(0.0, 1.0) } else { 0.0 };
                self.report(stage, self.done_weight + f * weight);
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        let err = err_thread.join().unwrap_or_default();
        if self.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        if !status.success() {
            let tail: Vec<&str> = err.lines().rev().take(6).collect();
            let tail: Vec<&str> = tail.into_iter().rev().collect();
            return Err(format!("ffmpeg failed during {stage}:\n{}", tail.join("\n")));
        }
        self.done_weight += weight;
        self.report(stage, self.done_weight);
        Ok(())
    }

    fn report(&self, stage: &str, w: f64) {
        let frac = if self.total_weight > 0.0 { (w / self.total_weight) as f32 } else { 0.0 };
        let _ = self.tx.send(Msg::Progress { frac: frac.clamp(0.0, 1.0), stage: stage.to_string() });
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, String> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("vidtrimmer-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&p).map_err(|e| format!("could not create temp dir: {e}"))?;
        Ok(Self(p))
    }
    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn s<T: AsRef<str>>(v: T) -> String {
    v.as_ref().to_string()
}

fn p(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `files`: (path, exact duration). Giving the duration stops the concat demuxer from guessing it
/// from container metadata, which leaves small timestamp gaps at the joins.
fn concat_list(dir: &TempDir, name: &str, files: &[(PathBuf, f64)]) -> Result<PathBuf, String> {
    let mut txt = String::from("ffconcat version 1.0\n");
    for (f, dur) in files {
        // ffconcat quoting: wrap in single quotes, escape embedded quotes
        txt.push_str(&format!("file '{}'\nduration {}\n", p(f).replace('\'', "'\\''"), ts(*dur)));
    }
    let path = dir.file(name);
    std::fs::write(&path, txt).map_err(|e| e.to_string())?;
    Ok(path)
}

fn container_args(out: &Path, strip_markers: bool) -> Vec<String> {
    let mut v = match src_ext(out).as_str() {
        "mp4" | "mov" | "m4v" => vec![s("-movflags"), s("+faststart")],
        _ => vec![],
    };
    if strip_markers {
        v.extend([s("-map_chapters"), s("-1")]);
    }
    v
}

/// Appears in the error of an export whose (imperfect) output file was kept.
const KEPT_MARK: &str = "closest result kept";

/// Run the export on the current thread (call from a worker thread).
pub fn run(mut job: Job, tx: Sender<Msg>, cancel: Arc<AtomicBool>) {
    let res = run_inner(&mut job, &tx, &cancel);
    // a fit-size export that missed its target keeps its closest attempt
    if res.as_ref().is_err_and(|e| !(job.keep_closest && e.contains(KEPT_MARK))) {
        let _ = std::fs::remove_file(&job.output);
    }
    let _ = tx.send(Msg::Done(res.map(|_| job.output.clone())));
}

fn run_inner(job: &mut Job, tx: &Sender<Msg>, cancel: &AtomicBool) -> Result<(), String> {
    if job.parts.is_empty() || job.sources.is_empty() {
        return Err("no sections marked".into());
    }
    if job.sources.iter().any(|s| s.path == job.output) {
        return Err("output would overwrite a source".into());
    }
    check_compatible(&job.sources)?;
    if let Some(&bad) = job.audio_tracks.iter().find(|&&k| k >= job.info().audio.len()) {
        return Err(format!("audio track {} does not exist", bad + 1));
    }
    if !job.info().has_video() && job.audio_tracks.is_empty() {
        return Err("nothing to export: no video and all audio tracks removed".into());
    }
    let mode = effective_mode(job.mode, job.info(), &job.effects);
    let used: Vec<usize> = {
        let mut u: Vec<usize> = job.parts.iter().map(|p| p.src).collect();
        u.sort_unstable();
        u.dedup();
        u
    };
    for &i in &used {
        let src = &mut job.sources[i];
        if matches!(mode, CutMode::Fast | CutMode::Smart) && src.info.has_video() && src.keyframes.is_none() {
            let _ = tx.send(Msg::Progress { frac: 0.0, stage: "reading keyframes".into() });
            src.keyframes = Some(probe::keyframes(&src.path, src.info.start_time)?);
        }
        if mode == CutMode::FitSize && job.drop_duplicates && src.info.has_video() && src.unique_fps.is_none() {
            let _ = tx.send(Msg::Progress { frac: 0.0, stage: "counting unique frames".into() });
            src.unique_fps = probe::unique_fps(&src.path, src.info.duration).ok();
        }
    }
    let tmp = TempDir::new()?;
    match mode {
        CutMode::Fast => fast(job, &tmp, tx, cancel),
        CutMode::Smart => smart(job, &tmp, tx, cancel),
        CutMode::Accurate => accurate(job, tx, cancel),
        CutMode::FitSize => fit_size(job, &tmp, tx, cancel),
    }
}

/// Stream copy; each section starts at the keyframe at or before its in point.
fn fast(job: &Job, tmp: &TempDir, tx: &Sender<Msg>, cancel: &AtomicBool) -> Result<(), String> {
    let spans: Vec<Part> = job
        .parts
        .iter()
        .map(|pt| {
            let src = &job.sources[pt.src];
            let kfs = src.keyframes.as_deref().unwrap_or(&[]);
            let start = if src.info.has_video() { probe::kf_at_or_before(kfs, pt.start) } else { pt.start };
            Part { start, ..*pt }
        })
        .collect();
    let total: f64 = spans.iter().map(Part::len).sum();
    let single = spans.len() == 1;
    let mut r = Runner { tx, cancel, total_weight: total, done_weight: 0.0 };

    let maps = |args: &mut Vec<String>| {
        args.extend([s("-map"), s("0:v:0?")]);
        for &k in &job.audio_tracks {
            args.extend([s("-map"), format!("0:a:{k}")]);
        }
    };
    if single {
        let pt = &spans[0];
        let (a, b) = (pt.start, pt.end);
        let mut args = vec![
            // nudge past the keyframe so the demuxer seeks exactly onto it, not the one before
            s("-ss"), ts(a + 0.0005), s("-i"), job.path(pt), s("-t"), ts(copy_len(b - a, job.info())),
        ];
        maps(&mut args);
        args.extend([s("-c"), s("copy"), s("-avoid_negative_ts"), s("make_zero")]);
        args.extend(container_args(&job.output, job.strip_markers));
        args.push(p(&job.output));
        return r.ffmpeg("copying", &args, total, total);
    }
    // Several parts (sections and/or clips): copy each to its own file, then join. A copied part
    // can start with a little audio before its first video keyframe; joining from each part's
    // first video frame (concat in point) keeps video continuous across every join, including
    // joins between different clips.
    let mut list = String::from("ffconcat version 1.0\n");
    for (i, pt) in spans.iter().enumerate() {
        let (a, b) = (pt.start, pt.end);
        let out = tmp.file(&format!("part{i}.mkv"));
        let mut args = vec![
            // nudge past the keyframe so the demuxer seeks exactly onto it, not the one before
            s("-ss"), ts(a + 0.0005), s("-i"), job.path(pt), s("-t"), ts(copy_len(b - a, job.info())),
        ];
        maps(&mut args);
        args.extend([s("-c"), s("copy"), s("-avoid_negative_ts"), s("make_zero"), p(&out)]);
        r.ffmpeg(&format!("copying part {}/{}", i + 1, spans.len()), &args, b - a, b - a)?;
        let len = part_len(&out, b - a, job.info());
        let vstart = if job.info().has_video() { first_video_pts(&out).unwrap_or(0.0) } else { 0.0 };
        list.push_str(&format!(
            "file '{}'\ninpoint {}\noutpoint {}\n",
            p(&out).replace('\'', "'\\''"),
            ts(vstart),
            ts(vstart + len)
        ));
    }
    let list_path = tmp.file("parts.txt");
    std::fs::write(&list_path, list).map_err(|e| e.to_string())?;
    let mut args = vec![s("-f"), s("concat"), s("-safe"), s("0"), s("-i"), p(&list_path), s("-map"), s("0"), s("-c"), s("copy")];
    args.extend(container_args(&job.output, job.strip_markers));
    args.push(p(&job.output));
    r.total_weight += total * 0.2;
    r.ffmpeg("joining", &args, total, total * 0.2)
}

/// Re-encode from each in point to the next keyframe, copy from there to the out point.
/// Audio is re-encoded in one pass (cheap) so it lines up exactly.
fn smart(job: &Job, tmp: &TempDir, tx: &Sender<Msg>, cancel: &AtomicBool) -> Result<(), String> {
    let info = job.info();
    if !info.has_video() {
        return accurate(job, tx, cancel);
    }
    let (encoder, tag) = smart_encoder(info).ok_or("no matching encoder for smart mode")?;
    let frame = if info.fps > 0.0 { 1.0 / info.fps } else { 1.0 / 30.0 };
    let total = job.total();
    let naudio = job.audio_tracks.len();

    // (part, encode?) pieces
    let mut pieces: Vec<(Part, bool)> = Vec::new();
    for pt in &job.parts {
        let kfs = job.sources[pt.src].keyframes.as_deref().unwrap_or(&[]);
        match probe::kf_at_or_after(kfs, pt.start) {
            Some(k) if k < pt.end - frame => {
                if k - pt.start > frame * 0.5 {
                    pieces.push((Part { end: k, ..*pt }, true));
                }
                pieces.push((Part { start: k, ..*pt }, false));
            }
            _ => pieces.push((*pt, true)),
        }
    }
    let enc_len: f64 = pieces.iter().filter(|p| p.1).map(|p| p.0.len()).sum();
    // re-encoding costs far more per second than copying
    let enc_w = 8.0;
    let total_weight = enc_len * enc_w + (total - enc_len) + if naudio > 0 { total * 0.5 } else { 0.0 } + total * 0.2;
    let mut r = Runner { tx, cancel, total_weight, done_weight: 0.0 };

    let mut parts = Vec::new();
    for (i, (pt, encode)) in pieces.iter().enumerate() {
        let (a, b, encode) = (pt.start, pt.end, *encode);
        let out = tmp.file(&format!("v{i}.ts"));
        let seek = if encode { a - quarter_frame(info) } else { a + 0.0005 };
        // re-encoded edge: from just before a to just before b (= the keyframe that follows)
        let len = if encode { (b - half_frame(info)) - seek } else { copy_len(b - a, info) };
        let mut args = vec![s("-ss"), ts(seek), s("-i"), job.path(pt), s("-t"), ts(len)];
        args.extend([s("-map"), s("0:v:0"), s("-an"), s("-sn"), s("-dn")]);
        if encode {
            args.extend([s("-c:v"), s(encoder), s("-preset"), job.preset.clone(), s("-crf"), job.crf.to_string()]);
            if let Some(pf) = &info.pix_fmt {
                args.extend([s("-pix_fmt"), pf.clone()]);
            }
            if encoder == "libx265" {
                args.extend([s("-x265-params"), s("log-level=error")]);
            }
        } else {
            args.extend([s("-c:v"), s("copy")]);
        }
        args.extend([s("-f"), s("mpegts"), p(&out)]);
        let (stage, w) = if encode {
            (format!("encoding edge {}/{}", i + 1, pieces.len()), (b - a) * enc_w)
        } else {
            (format!("copying {}/{}", i + 1, pieces.len()), b - a)
        };
        r.ffmpeg(&stage, &args, b - a, w)?;
        let len = if encode { b - a } else { part_len(&out, b - a, info) };
        parts.push((out, len));
    }
    let vlist = concat_list(tmp, "video.txt", &parts)?;
    let out_ext = src_ext(&job.output);

    let audio = if naudio > 0 {
        let apath = tmp.file("audio.mka");
        let mut args = Vec::new();
        let q = quarter_frame(info);
        for pt in &job.parts {
            args.extend([s("-ss"), ts(pt.start - q), s("-to"), ts(pt.end - q), s("-i"), job.path(pt)]);
        }
        let n = job.parts.len();
        let mut graph = String::new();
        for (j, &k) in job.audio_tracks.iter().enumerate() {
            for i in 0..n {
                graph.push_str(&format!("[{i}:a:{k}]"));
            }
            graph.push_str(&format!("concat=n={n}:v=0:a=1[a{j}];"));
        }
        graph.pop();
        args.extend([s("-filter_complex"), graph]);
        for (j, &k) in job.audio_tracks.iter().enumerate() {
            args.extend([s("-map"), format!("[a{j}]")]);
            args.extend(audio_stream_args(info, k, j, &out_ext));
        }
        args.push(p(&apath));
        r.ffmpeg("encoding audio", &args, total, total * 0.5)?;
        Some(apath)
    } else {
        None
    };

    let mut args = vec![s("-f"), s("concat"), s("-safe"), s("0"), s("-i"), p(&vlist)];
    if let Some(a) = &audio {
        args.extend([s("-i"), p(a)]);
    }
    args.extend([s("-map"), s("0:v")]);
    if audio.is_some() {
        args.extend([s("-map"), s("1:a")]);
    }
    args.extend([s("-c"), s("copy")]);
    if matches!(out_ext.as_str(), "mp4" | "mov" | "m4v") {
        // the re-encoded edges carry different codec parameters than the copied parts;
        // avc3/hev1 keeps them in-band so players switch cleanly
        args.extend([s("-tag:v"), s(tag)]);
    }
    args.extend(container_args(&job.output, job.strip_markers));
    args.push(p(&job.output));
    r.ffmpeg("joining", &args, total, total * 0.2)
}

/// Inputs + filter graph that trims every section and joins them. Outputs are labelled `[v]`
/// (if the source has video) and `[a0]`, `[a1]`, ... for the kept audio tracks.
fn trim_concat(job: &Job) -> (Vec<String>, String) {
    let info = job.info();
    let n = job.parts.len();
    let naudio = job.audio_tracks.len();
    let v = usize::from(info.has_video());
    let mut args = Vec::new();
    let (q, h) = (quarter_frame(info), half_frame(info));
    for pt in &job.parts {
        args.extend([s("-ss"), ts(pt.start - q), s("-to"), ts(pt.end - h), s("-i"), job.path(pt)]);
    }
    // reset each section to start at 0 so the joins don't inherit the quarter-frame offset
    let mut graph = String::new();
    for i in 0..n {
        if v == 1 {
            graph.push_str(&format!("[{i}:v:0]setpts=PTS-STARTPTS[v{i}];"));
        }
        for (j, &k) in job.audio_tracks.iter().enumerate() {
            graph.push_str(&format!("[{i}:a:{k}]asetpts=PTS-STARTPTS[a{i}_{j}];"));
        }
    }
    for i in 0..n {
        if v == 1 {
            graph.push_str(&format!("[v{i}]"));
        }
        for j in 0..naudio {
            graph.push_str(&format!("[a{i}_{j}]"));
        }
    }
    graph.push_str(&format!("concat=n={n}:v={v}:a={naudio}"));
    let fx = if v == 1 { job.effects.graph("vjoin", "v", info.width, info.height, true) } else { None };
    if v == 1 {
        graph.push_str(if fx.is_some() { "[vjoin]" } else { "[v]" });
    }
    for j in 0..naudio {
        graph.push_str(&format!("[a{j}]"));
    }
    if let Some(fx) = fx {
        graph.push(';');
        graph.push_str(&fx);
    }
    (args, graph)
}

/// Full re-encode, frame exact.
fn accurate(job: &Job, tx: &Sender<Msg>, cancel: &AtomicBool) -> Result<(), String> {
    let info = job.info();
    let total = job.total();
    let mut r = Runner { tx, cancel, total_weight: total, done_weight: 0.0 };
    let out_ext = src_ext(&job.output);

    let (mut args, graph) = trim_concat(job);
    args.extend([s("-filter_complex"), graph]);
    if info.has_video() {
        args.extend([
            s("-map"), s("[v]"), s("-c:v"), s("libx264"), s("-preset"), job.preset.clone(),
            s("-crf"), job.crf.to_string(), s("-pix_fmt"), s("yuv420p"),
            // keep source frame timing; don't let the muxer duplicate/drop frames
            s("-fps_mode"), s("passthrough"),
        ]);
    }
    for (j, &k) in job.audio_tracks.iter().enumerate() {
        args.extend([s("-map"), format!("[a{j}]")]);
        args.extend(audio_stream_args(info, k, j, &out_ext));
    }
    args.extend(container_args(&job.output, job.strip_markers));
    args.push(p(&job.output));
    r.ffmpeg("encoding", &args, total, total)
}

// ---------------------------------------------------------------------------------------------
// Fit size: two-pass encode at a bitrate computed from the target size.

/// Below this many bits per pixel per frame, x264 output gets visibly blocky; step down the
/// resolution / frame rate instead.
const MIN_BPP: f64 = 0.04;
/// Lowest video bitrate (kbit/s) we're willing to produce.
const MIN_VIDEO_KBPS: f64 = 60.0;
/// Per-track audio bitrate (mono, 16 kHz) when audio is crunched.
const CRUNCH_AUDIO_KBPS: u32 = 10;
/// Floor when restrictions are lifted.
const MIN_VIDEO_KBPS_UNRESTRICTED: f64 = 4.0;

#[derive(Clone, Debug, PartialEq)]
pub struct FitPlan {
    pub video_kbps: u32,
    /// per kept audio track
    pub audio_kbps: Vec<u32>,
    /// audio is downmixed to mono 16 kHz
    pub audio_crunched: bool,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// output resolution differs from the source
    pub scaled: bool,
    /// output frame rate differs from the source
    pub fps_changed: bool,
    /// drop repeated frames (variable frame rate output)
    pub dedupe: bool,
    /// frames per second that actually get encoded
    pub effective_fps: f64,
    /// video bitrate was limited to the source's (a bigger target wouldn't look any better)
    pub capped: bool,
}

/// Count a source as having repeated frames when at least this share of frames are duplicates.
const DEDUPE_MIN_SHARE: f64 = 0.10;

impl FitPlan {
    pub fn describe(&self) -> String {
        let audio: u32 = self.audio_kbps.iter().sum();
        let mut s = format!("video {}", kbps(self.video_kbps));
        if self.capped {
            s.push_str(" (source bitrate)");
        }
        if !self.audio_kbps.is_empty() {
            s.push_str(&format!(" · audio {}{}", kbps(audio), if self.audio_crunched { " (crunched)" } else { "" }));
        }
        if self.width > 0 {
            s.push_str(&format!(" · {}×{} @ {:.0}", self.width, self.height, self.fps));
            if self.dedupe {
                s.push_str(&format!(" (≈{:.0} unique)", self.effective_fps));
            }
        }
        s
    }
}

fn kbps(k: u32) -> String {
    if k >= 1000 { format!("{:.1} Mbit/s", k as f64 / 1000.0) } else { format!("{k} kbit/s") }
}

/// Usable bits after leaving room for MP4 overhead (headers, index; ~1-2% plus a fixed part).
fn usable_bits(target_bytes: u64) -> f64 {
    ((target_bytes as f64) * 0.975 - 40_000.0).max(0.0) * 8.0
}

/// AAC bitrate for one track given the overall budget (kbit/s).
fn audio_kbps_for(total_kbps: f64, channels: u32, unrestricted: bool, crunch: bool) -> u32 {
    let stereo = channels != 1;
    match total_kbps {
        _ if crunch => CRUNCH_AUDIO_KBPS,
        t if unrestricted && t < 100.0 => if stereo { 24 } else { 16 },
        t if t >= 2000.0 => if stereo { 160 } else { 96 },
        t if t >= 1000.0 => if stereo { 128 } else { 80 },
        t if t >= 500.0 => if stereo { 96 } else { 64 },
        t if t >= 250.0 => if stereo { 64 } else { 48 },
        _ => if stereo { 48 } else { 32 },
    }
}

/// Lower the frame rate to `cap`, halving 59.94 -> 29.97 style rates instead of rounding.
fn capped_fps(src: f64, cap: f64) -> f64 {
    if src <= cap + 0.5 {
        src
    } else if (src / 2.0 - cap).abs() < 1.0 {
        src / 2.0
    } else {
        cap
    }
}

#[cfg(test)]
pub fn plan_fit(
    info: &MediaInfo,
    duration: f64,
    target_bytes: u64,
    audio_tracks: &[usize],
    allow_downscale: bool,
    unique_fps: Option<f64>,
) -> Result<FitPlan, String> {
    plan_fit_ex(info, duration, target_bytes, audio_tracks, allow_downscale, false, false, unique_fps)
}

/// `unrestricted`: keep stepping resolution / frame rate / bitrate / audio down as far as needed
/// (ignores `allow_downscale`); only fails when even the floor can't fit.
pub fn plan_fit_ex(
    info: &MediaInfo,
    duration: f64,
    target_bytes: u64,
    audio_tracks: &[usize],
    allow_downscale: bool,
    unrestricted: bool,
    crunch_audio: bool,
    // Some(unique fps) to drop repeated frames, None to keep every frame
    unique_fps: Option<f64>,
) -> Result<FitPlan, String> {
    if duration <= 0.0 {
        return Err("nothing marked".into());
    }
    let total_kbps = usable_bits(target_bytes) / duration / 1000.0;
    let audio_kbps: Vec<u32> = audio_tracks
        .iter()
        .map(|&k| audio_kbps_for(total_kbps, info.audio.get(k).map(|a| a.channels).unwrap_or(2), unrestricted, crunch_audio))
        .collect();
    let audio_sum: f64 = audio_kbps.iter().map(|&a| a as f64).sum();

    if !info.has_video() {
        if audio_sum > total_kbps {
            return Err(too_small(duration, audio_sum, target_bytes));
        }
        return Ok(FitPlan {
            video_kbps: 0,
            audio_kbps,
            audio_crunched: crunch_audio,
            width: 0,
            height: 0,
            fps: 0.0,
            scaled: false,
            fps_changed: false,
            dedupe: false,
            effective_fps: 0.0,
            capped: false,
        });
    }
    let mut video_kbps = total_kbps - audio_sum;
    let floor = if unrestricted { MIN_VIDEO_KBPS_UNRESTRICTED } else { MIN_VIDEO_KBPS };
    if video_kbps < floor {
        return Err(too_small(duration, audio_sum + floor, target_bytes));
    }
    // re-encoding above the source bitrate only makes a bigger file, not a better one
    let capped = info.video_kbps > 0.0 && video_kbps > info.video_kbps;
    if capped {
        video_kbps = info.video_kbps;
    }

    let (sw, sh) = (info.width.max(2), info.height.max(2));
    let sfps = if info.fps > 0.0 { info.fps } else { 30.0 };
    let dedupe = unique_fps.is_some_and(|u| u > 0.0 && u < sfps * (1.0 - DEDUPE_MIN_SHARE));
    // frames actually encoded per second at a given output frame rate
    let effective = |out_fps: f64| match unique_fps {
        Some(u) if dedupe => u.min(out_fps),
        _ => out_fps,
    };
    // (max height, max fps), best quality first
    let mut ladder: Vec<(u32, f64)> =
        vec![(sh, sfps), (sh, 30.0), (720, 60.0), (720, 30.0), (540, 30.0), (480, 30.0), (360, 30.0), (240, 30.0)];
    if unrestricted {
        ladder.extend([(240, 15.0), (180, 15.0), (144, 15.0), (144, 10.0), (108, 10.0), (96, 8.0), (72, 5.0), (48, 2.0)]);
    }
    let mut choice = (sh, sfps);
    if allow_downscale || unrestricted {
        let mut last = choice;
        for &(hcap, fcap) in &ladder {
            let h = hcap.min(sh);
            let f = capped_fps(sfps, fcap);
            let w = sw as f64 * h as f64 / sh as f64;
            last = (h, f);
            if video_kbps * 1000.0 / (w * h as f64 * effective(f)) >= MIN_BPP {
                break;
            }
        }
        choice = last;
    }
    let (h, fps) = choice;
    // keep aspect, even dimensions for yuv420p
    let even = |x: f64| ((x / 2.0).round() as u32 * 2).max(2);
    let width = if h == sh { sw } else { even(sw as f64 * h as f64 / sh as f64) };
    let height = if h == sh { sh } else { even(h as f64) };
    Ok(FitPlan {
        video_kbps: video_kbps.floor() as u32,
        audio_kbps,
        audio_crunched: crunch_audio,
        width,
        height,
        fps,
        scaled: height != sh,
        fps_changed: (fps - sfps).abs() > 0.01,
        dedupe,
        effective_fps: effective(fps),
        capped,
    })
}

fn too_small(duration: f64, kbps_needed: f64, target_bytes: u64) -> String {
    let needed = (kbps_needed * 1000.0 * duration / 8.0 + 40_000.0) / 0.975;
    format!(
        "{:.1} MB is too small for {:.1}s; it needs at least ~{:.1} MB (or shorter sections)",
        target_bytes as f64 / 1e6,
        duration,
        needed / 1e6
    )
}

fn fit_size(job: &Job, tmp: &TempDir, tx: &Sender<Msg>, cancel: &AtomicBool) -> Result<(), String> {
    let info = job.info();
    let total = job.total();
    let unique = if job.drop_duplicates { job.unique_fps() } else { None };
    let plan_info = info_after_effects(info, &job.effects);
    let mut plan = plan_fit_ex(&plan_info, total, job.target_bytes, &job.audio_tracks, job.allow_downscale, job.unrestricted, job.crunch_audio, unique)?;
    let _ = tx.send(Msg::Progress { frac: 0.0, stage: format!("plan: {}", plan.describe()) });
    let has_v = info.has_video();
    // pass 1 is cheaper than pass 2; a retry adds another pass 2
    let mut r = Runner { tx, cancel, total_weight: total * if has_v { 2.0 } else { 1.0 }, done_weight: 0.0 };

    let (inputs, mut graph) = trim_concat(job);
    let mut vlabel = "[v]".to_string();
    if has_v && (plan.fps_changed || plan.scaled || plan.dedupe) {
        let mut chain = Vec::new();
        if plan.fps_changed {
            chain.push(format!("fps={:.6}", plan.fps));
        }
        if plan.dedupe {
            // drop runs of repeated frames, but keep ~6-7 fps in fully static scenes
            let max = (plan.fps / 8.0).round().max(2.0) as u32;
            chain.push(format!("mpdecimate=max={max}"));
        }
        if plan.scaled {
            chain.push(format!("scale={}:{}:flags=lanczos", plan.width, plan.height));
        }
        graph.push_str(&format!(";[v]{}[vf]", chain.join(",")));
        vlabel = "[vf]".into();
    }
    let passlog = p(&tmp.file("x264"));

    let build_to = |plan: &FitPlan, pass: u8, out: &str| -> Vec<String> {
        let mut args = inputs.clone();
        args.extend([s("-filter_complex"), graph.clone()]);
        if has_v {
            args.extend([
                s("-map"), vlabel.clone(), s("-c:v"), s("libx264"), s("-preset"), job.preset.clone(),
                s("-b:v"), format!("{}k", plan.video_kbps), s("-pix_fmt"), s("yuv420p"),
                s("-pass"), pass.to_string(), s("-passlogfile"), passlog.clone(),
            ]);
            if !plan.fps_changed || plan.dedupe {
                // keep source timestamps (variable frame rate when duplicates were dropped)
                args.extend([s("-fps_mode"), s("passthrough")]);
            }
        }
        for (j, &k) in job.audio_tracks.iter().enumerate() {
            args.extend([s("-map"), format!("[a{j}]"), format!("-c:a:{j}"), s("aac"), format!("-b:a:{j}"), format!("{}k", plan.audio_kbps[j])]);
            if plan.audio_crunched {
                args.extend([format!("-ac:a:{j}"), s("1"), format!("-ar:a:{j}"), s("16000")]);
            }
            let t = &info.audio[k];
            if let Some(title) = &t.title {
                args.extend([format!("-metadata:s:a:{j}"), format!("title={title}")]);
            }
            if let Some(l) = &t.language {
                args.extend([format!("-metadata:s:a:{j}"), format!("language={l}")]);
            }
        }
        if pass == 1 {
            args.extend([s("-f"), s("null"), s("-")]);
        } else {
            if job.strip_markers {
                args.extend([s("-map_chapters"), s("-1")]);
            }
            args.extend([s("-movflags"), s("+faststart"), out.to_string()]);
        }
        args
    };
    let build = |plan: &FitPlan, pass: u8| build_to(plan, pass, &p(&job.output));

    if has_v {
        r.ffmpeg("analysing (pass 1/2)", &build(&plan, 1), total, total * 0.8)?;
        r.ffmpeg("encoding (pass 2/2)", &build(&plan, 2), total, total * 1.2)?;
    } else {
        // audio only: a single pass hits the bitrate closely
        r.ffmpeg("encoding audio", &build(&plan, 2), total, total)?;
    }

    // two-pass usually lands within ~1-2%; if it overshot, shrink the video bitrate and redo pass 2
    let (attempts, floor) =
        if job.unrestricted { (4, MIN_VIDEO_KBPS_UNRESTRICTED) } else { (2, MIN_VIDEO_KBPS) };
    for attempt in 1..=attempts {
        let size = std::fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0);
        if size <= job.target_bytes || !has_v {
            break;
        }
        let ratio = job.target_bytes as f64 / size as f64;
        plan.video_kbps = ((plan.video_kbps as f64) * ratio * 0.97).floor().max(floor) as u32;
        r.total_weight += total * 1.2;
        // encode to a side file so a failed or worse retry can't lose the best result so far
        let side = tmp.file("retry.mp4");
        let res = r.ffmpeg(&format!("re-encoding smaller (try {attempt})"), &build_to(&plan, 2, &p(&side)), total, total * 1.2);
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return res;
        }
        let new_size = std::fs::metadata(&side).map(|m| m.len()).unwrap_or(u64::MAX);
        if res.is_ok() && new_size < size {
            std::fs::copy(&side, &job.output).map_err(|e| format!("could not store the result: {e}"))?;
        } else {
            break;
        }
    }
    let size = std::fs::metadata(&job.output).map(|m| m.len()).unwrap_or(0);
    if size > job.target_bytes {
        return Err(format!(
            "could not get under {:.1} MB; {}",
            job.target_bytes as f64 / 1e6,
            if job.keep_closest {
                format!("{KEPT_MARK}: {:.2} MB at {}", size as f64 / 1e6, job.output.display())
            } else {
                format!("closest attempt was {:.2} MB and was discarded", size as f64 / 1e6)
            }
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::AudioTrack;

    fn gsr() -> MediaInfo {
        MediaInfo {
            duration: 60.0,
            vcodec: Some("h264".into()),
            width: 1920,
            height: 1080,
            fps: 60.0,
            audio: vec![AudioTrack { codec: "opus".into(), channels: 2, ..Default::default() }],
            ..Default::default()
        }
    }

    #[test]
    fn short_clip_keeps_full_quality() {
        let p = plan_fit(&gsr(), 10.0, 10_000_000, &[0], true, None).unwrap();
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60.0));
        assert!(p.video_kbps > 7000, "{p:?}");
    }

    #[test]
    fn long_clip_steps_down() {
        let p = plan_fit(&gsr(), 60.0, 10_000_000, &[0], true, None).unwrap();
        assert!(p.height < 1080 || p.fps < 60.0, "{p:?}");
        assert_eq!(p.width % 2, 0);
        assert_eq!(p.height % 2, 0);
        // budget respected
        let bits = (p.video_kbps + p.audio_kbps.iter().sum::<u32>()) as f64 * 1000.0 * 60.0;
        assert!(bits <= 10_000_000.0 * 8.0, "{p:?}");
    }

    #[test]
    fn no_downscale_keeps_source() {
        let p = plan_fit(&gsr(), 60.0, 10_000_000, &[0], false, None).unwrap();
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60.0));
    }

    #[test]
    fn unrestricted_steps_down_further() {
        // 60s into 0.3 MB: the normal plan refuses, unrestricted finds something
        assert!(plan_fit(&gsr(), 60.0, 300_000, &[0], true, None).is_err());
        let p = plan_fit_ex(&gsr(), 60.0, 300_000, &[0], false, true, false, None).unwrap();
        assert!(p.height < 240 && p.fps < 30.0, "{p:?}");
        let bits = (p.video_kbps + p.audio_kbps.iter().sum::<u32>()) as f64 * 1000.0 * 60.0;
        assert!(bits <= 300_000.0 * 8.0, "{p:?}");
        // still impossible when the container overhead alone doesn't fit
        assert!(plan_fit_ex(&gsr(), 60.0, 50_000, &[0], false, true, false, None).is_err());
    }

    #[test]
    fn crunched_audio_gives_video_more() {
        let a = plan_fit_ex(&gsr(), 60.0, 3_000_000, &[0], true, false, false, None).unwrap();
        let b = plan_fit_ex(&gsr(), 60.0, 3_000_000, &[0], true, false, true, None).unwrap();
        assert_eq!(b.audio_kbps, vec![10]);
        assert!(b.video_kbps > a.video_kbps, "{a:?} {b:?}");
    }

    #[test]
    fn too_small_is_an_error() {
        assert!(plan_fit(&gsr(), 600.0, 1_000_000, &[0], true, None).is_err());
    }

    #[test]
    fn duplicates_buy_resolution() {
        // 30s into 10 MB: without dedupe this has to step down; at ~20 unique fps it doesn't need to as much
        let plain = plan_fit(&gsr(), 30.0, 10_000_000, &[0], true, None).unwrap();
        let dedup = plan_fit(&gsr(), 30.0, 10_000_000, &[0], true, Some(20.0)).unwrap();
        assert!(dedup.dedupe);
        assert!(dedup.height * dedup.width >= plain.height * plain.width, "{plain:?} vs {dedup:?}");
        assert!(dedup.effective_fps <= 20.0);
    }

    #[test]
    fn big_target_caps_at_source_bitrate() {
        let info = MediaInfo { video_kbps: 29_000.0, ..gsr() };
        let p = plan_fit(&info, 60.0, 500_000_000, &[0], true, None).unwrap();
        assert!(p.capped);
        assert_eq!(p.video_kbps, 29_000);
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60.0));
        // unknown source bitrate: no cap
        assert!(!plan_fit(&gsr(), 60.0, 500_000_000, &[0], true, None).unwrap().capped);
    }

    #[test]
    fn nearly_all_unique_is_not_deduped() {
        let p = plan_fit(&gsr(), 10.0, 10_000_000, &[0], true, Some(59.2)).unwrap();
        assert!(!p.dedupe);
    }

    #[test]
    fn halves_ntsc_rates() {
        assert!((capped_fps(59.94, 30.0) - 29.97).abs() < 0.01);
        assert_eq!(capped_fps(60.0, 30.0), 30.0);
        assert_eq!(capped_fps(25.0, 30.0), 25.0);
    }
}
