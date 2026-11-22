//! One or more clips laid out on a single time axis.
//!
//! Each clip has an `offset`: where its own t=0 sits on the combined timeline. Consecutive clips
//! may overlap (replays saved a few seconds apart contain the same footage); playback switches
//! from one clip to the next at a stitch point inside the overlap. Without overlap clips sit back
//! to back. Combined time is therefore "real" time: moving a stitch point doesn't move anything.

use crate::export::{Part, Source};
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Clip {
    pub src: Source,
    /// combined-timeline position of this clip's t=0
    pub offset: f64,
    /// how the offset was decided, for display
    pub placed: Placement,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Placement {
    /// first clip, or appended back to back
    BackToBack,
    /// matched by comparing the pictures in the overlap (mean pixel difference, 0-255)
    Matched { score: f32 },
    /// moved by hand
    Manual,
}

#[derive(Clone, Debug, Default)]
pub struct Timeline {
    pub clips: Vec<Clip>,
    /// combined time where playback switches from clip i to clip i+1 (len = clips - 1)
    pub stitches: Vec<f64>,
}

impl Timeline {
    pub fn single(src: Source) -> Self {
        Self { clips: vec![Clip { src, offset: 0.0, placed: Placement::BackToBack }], stitches: vec![] }
    }

    pub fn is_empty(&self) -> bool {
        self.clips.is_empty()
    }

    pub fn len(&self) -> usize {
        self.clips.len()
    }

    pub fn end_of(&self, i: usize) -> f64 {
        self.clips[i].offset + self.clips[i].src.info.duration
    }

    pub fn duration(&self) -> f64 {
        match self.clips.last() {
            Some(_) => self.end_of(self.clips.len() - 1),
            None => 0.0,
        }
    }

    /// Range a stitch between clip i and i+1 may sit in: their overlap, or the single point
    /// where they meet.
    pub fn stitch_range(&self, i: usize) -> (f64, f64) {
        let lo = self.clips[i + 1].offset;
        let hi = self.end_of(i);
        if hi > lo { (lo, hi) } else { (hi, hi) }
    }

    /// Recompute offsets that must follow from earlier clips (back-to-back placement) and keep
    /// every stitch inside its allowed range. Call after any change.
    pub fn normalize(&mut self) {
        for i in 1..self.clips.len() {
            if self.clips[i].placed == Placement::BackToBack {
                self.clips[i].offset = self.end_of(i - 1);
            }
            // a clip may not start before the previous one (keeps the order meaningful), and the
            // combined timeline has no holes: a clip can't start after the previous one ends
            self.clips[i].offset = self.clips[i].offset.max(self.clips[i - 1].offset).min(self.end_of(i - 1));
        }
        self.stitches.resize(self.clips.len().saturating_sub(1), 0.0);
        for i in 0..self.stitches.len() {
            let (lo, hi) = self.stitch_range(i);
            let s = self.stitches[i];
            self.stitches[i] = if s.is_finite() && s > 0.0 { s.clamp(lo, hi) } else { (lo + hi) / 2.0 };
        }
    }

    /// Move clip `i` and everything after it by `dt` (keeps later clips aligned to it).
    pub fn shift_from(&mut self, i: usize, dt: f64) {
        for c in &mut self.clips[i..] {
            c.offset += dt;
        }
        for s in self.stitches.iter_mut().skip(i) {
            *s += dt;
        }
        if let Some(c) = self.clips.get_mut(i) {
            c.placed = Placement::Manual;
        }
        self.normalize();
    }

    /// Remove clip `i`; neighbours are re-joined (back to back if they don't overlap).
    pub fn remove(&mut self, i: usize) {
        if i >= self.clips.len() {
            return;
        }
        self.clips.remove(i);
        if !self.stitches.is_empty() {
            self.stitches.remove(i.min(self.stitches.len() - 1));
        }
        if let Some(first) = self.clips.first_mut() {
            // the timeline always starts at the first clip
            let dt = -first.offset;
            if dt != 0.0 {
                for c in &mut self.clips {
                    c.offset += dt;
                }
                for s in &mut self.stitches {
                    *s += dt;
                }
            }
        }
        self.normalize();
        // the join that changed gets a fresh stitch point
        if i > 0 && i - 1 < self.stitches.len() {
            self.auto_stitch(i - 1);
        }
    }

    /// Unique frame rate over the whole timeline, once every clip is measured.
    pub fn unique_fps(&self) -> Option<f64> {
        let mut acc = 0.0;
        let mut total = 0.0;
        for p in self.pieces() {
            acc += self.clips[p.src].src.unique_fps? * p.len();
            total += p.len();
        }
        (total > 0.0).then(|| acc / total)
    }

    /// Default stitch in the overlap: the later clip's keyframe nearest the middle, so fast mode
    /// can switch files without re-encoding or repeating footage.
    pub fn auto_stitch(&mut self, i: usize) {
        let (lo, hi) = self.stitch_range(i);
        let mid = (lo + hi) / 2.0;
        let next = &self.clips[i + 1];
        let s = match next.src.keyframes.as_deref() {
            Some(kfs) if hi > lo => kfs
                .iter()
                .map(|k| k + next.offset)
                .filter(|&t| t >= lo && t <= hi)
                .min_by(|a, b| (a - mid).abs().total_cmp(&(b - mid).abs()))
                .unwrap_or(mid),
            _ => mid,
        };
        self.stitches[i] = s;
    }

    /// Stretch of each clip that is played: (clip, local start, local end), consecutive on the
    /// combined timeline.
    pub fn pieces(&self) -> Vec<Part> {
        let mut out = Vec::with_capacity(self.clips.len());
        for (i, c) in self.clips.iter().enumerate() {
            let from = if i == 0 { c.offset } else { self.stitches[i - 1] };
            let to = if i + 1 < self.clips.len() { self.stitches[i] } else { self.end_of(i) };
            if to > from {
                out.push(Part { src: i, start: from - c.offset, end: to - c.offset });
            }
        }
        out
    }

    /// Which clip is shown at combined time `t`, and the local time in it.
    #[cfg(test)]
    pub fn locate(&self, t: f64) -> Option<(usize, f64)> {
        let pieces = self.pieces();
        let last = pieces.last()?;
        for p in &pieces {
            let off = self.clips[p.src].offset;
            if t < p.end + off {
                return Some((p.src, (t - off).max(p.start)));
            }
        }
        Some((last.src, last.end))
    }

    /// Cut a combined-time range into per-clip parts (crossing stitches as needed).
    pub fn parts_for(&self, a: f64, b: f64) -> Vec<Part> {
        let mut out = Vec::new();
        for p in self.pieces() {
            let off = self.clips[p.src].offset;
            let (ps, pe) = (p.start + off, p.end + off);
            let (s, e) = (a.max(ps), b.min(pe));
            if e - s > 1e-6 {
                out.push(Part { src: p.src, start: s - off, end: e - off });
            }
        }
        out
    }

    /// mpv EDL that plays the pieces as one continuous video.
    pub fn edl(&self) -> String {
        let mut s = String::from("edl://");
        for (n, p) in self.pieces().iter().enumerate() {
            if n > 0 {
                s.push(';');
            }
            let path = self.clips[p.src].src.path.to_string_lossy();
            // %len% quoting: paths may contain , ; = and spaces
            s.push_str(&format!("%{}%{},{:.6},{:.6}", path.len(), path, p.start, p.len()));
        }
        s
    }

    /// Keyframes of all pieces in combined time (fast mode needs them per clip anyway).
    pub fn keyframes_combined(&self) -> Option<Vec<f64>> {
        let mut out = Vec::new();
        for p in self.pieces() {
            let c = &self.clips[p.src];
            let kfs = c.src.keyframes.as_ref()?;
            out.extend(kfs.iter().filter(|&&k| k >= p.start - 1e-6 && k <= p.end).map(|k| k + c.offset));
        }
        Some(out)
    }

}

/// Probe a file into a stitchable source (info + keyframes; unique fps is measured later).
pub fn load_source(path: &Path) -> Result<Source, String> {
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let info = crate::probe::probe(&path)?;
    let keyframes = if info.has_video() { crate::probe::keyframes(&path, info.start_time).ok() } else { None };
    Ok(Source { path, info, keyframes, unique_fps: None })
}

/// Lay sources out in recording order. With `auto_align`, each clip is matched against the one
/// before it; clips without a convincing overlap (or with auto-align off) go back to back.
/// `log` receives short progress messages.
pub fn assemble(mut sources: Vec<Source>, auto_align: bool, mut log: impl FnMut(String)) -> Timeline {
    // recording order: by end time from names / mtimes, falling back to the given order
    let keys: Vec<Option<f64>> = sources.iter().map(|s| end_time(&s.path)).collect();
    if keys.iter().all(Option::is_some) {
        let mut idx: Vec<usize> = (0..sources.len()).collect();
        idx.sort_by(|&x, &y| keys[x].unwrap().total_cmp(&keys[y].unwrap()));
        let mut taken: Vec<Option<Source>> = sources.into_iter().map(Some).collect();
        sources = idx.into_iter().map(|i| taken[i].take().unwrap()).collect();
    }
    let mut t = Timeline::default();
    for src in sources {
        let placed = match t.clips.last() {
            None => Clip { src, offset: 0.0, placed: Placement::BackToBack },
            Some(prev) if auto_align => {
                let name = src.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                log(format!("aligning {name}"));
                match crate::align::align(&prev.src, &src) {
                    Ok(Some(a)) => {
                        let offset = prev.offset + a.offset;
                        log(format!("{name}: overlap found (difference {:.1})", a.score));
                        Clip { src, offset, placed: Placement::Matched { score: a.score } }
                    }
                    Ok(None) => {
                        log(format!("{name}: no overlap found, placed after the previous clip"));
                        Clip { src, offset: 0.0, placed: Placement::BackToBack }
                    }
                    Err(e) => {
                        log(format!("{name}: alignment failed ({e}), placed after the previous clip"));
                        Clip { src, offset: 0.0, placed: Placement::BackToBack }
                    }
                }
            }
            Some(_) => Clip { src, offset: 0.0, placed: Placement::BackToBack },
        };
        t.clips.push(placed);
        t.normalize();
    }
    for i in 0..t.stitches.len() {
        t.auto_stitch(i);
    }
    t
}

/// Wall-clock end time from a recorder-style filename (…YYYY-MM-DD_HH-MM-SS…), as seconds.
/// GSR names replays after the moment they were saved, i.e. the end of the clip.
pub fn time_from_name(path: &Path) -> Option<f64> {
    let stem = path.file_stem()?.to_string_lossy();
    let b = stem.as_bytes();
    // find "dddd-dd-dd_dd-dd-dd"
    let pat = |i: usize| -> Option<f64> {
        let d = |j: usize, n: usize| -> Option<i64> { std::str::from_utf8(b.get(i + j..i + j + n)?).ok()?.parse().ok() };
        let sep = |j: usize, c: u8| b.get(i + j) == Some(&c);
        if !(sep(4, b'-') && sep(7, b'-') && (sep(10, b'_') || sep(10, b' ') || sep(10, b'T')) && sep(13, b'-') && sep(16, b'-')) {
            return None;
        }
        let (y, mo, da, h, mi, s) = (d(0, 4)?, d(5, 2)?, d(8, 2)?, d(11, 2)?, d(14, 2)?, d(17, 2)?);
        Some(days_from_civil(y, mo, da) as f64 * 86400.0 + (h * 3600 + mi * 60 + s) as f64)
    };
    (0..b.len().saturating_sub(18)).find_map(pat)
}

/// Days since 1970-01-01 (proleptic Gregorian); only differences matter here.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Estimated wall-clock end time of a clip: from its name, else its modification time.
pub fn end_time(path: &Path) -> Option<f64> {
    time_from_name(path).or_else(|| {
        let m = std::fs::metadata(path).ok()?.modified().ok()?;
        Some(m.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::MediaInfo;

    fn clip(name: &str, dur: f64, offset: f64, placed: Placement) -> Clip {
        Clip {
            src: Source {
                path: PathBuf::from(name),
                info: MediaInfo { duration: dur, ..Default::default() },
                keyframes: Some((0..(dur as usize / 2 + 1)).map(|k| k as f64 * 2.0).collect()),
                unique_fps: None,
            },
            offset,
            placed,
        }
    }

    #[test]
    fn names() {
        let a = time_from_name(Path::new("/x/Replay_2026-11-22_19-17-44.mp4")).unwrap();
        let b = time_from_name(Path::new("Replay_2026-11-22_19-18-18.mp4")).unwrap();
        assert_eq!(b - a, 34.0);
        // across midnight / month end
        let c = time_from_name(Path::new("Video_2026-11-30_23-59-50.mkv")).unwrap();
        let d = time_from_name(Path::new("Video_2026-12-01_00-00-10.mkv")).unwrap();
        assert_eq!(d - c, 20.0);
        assert!(time_from_name(Path::new("clip.mp4")).is_none());
    }

    #[test]
    fn overlapping_pieces_and_parts() {
        // A: 0..60, B placed at 35 (overlap 35..60)
        let mut t = Timeline::default();
        t.clips.push(clip("a", 60.0, 0.0, Placement::BackToBack));
        t.clips.push(clip("b", 60.0, 35.0, Placement::Matched { score: 1.0 }));
        t.normalize();
        assert_eq!(t.stitch_range(0), (35.0, 60.0));
        t.auto_stitch(0);
        // B keyframes every 2s from 35 -> nearest to 47.5 is 47 (local 12)
        assert_eq!(t.stitches[0], 47.0);
        assert_eq!(t.duration(), 95.0);
        let p = t.pieces();
        assert_eq!(p, vec![Part { src: 0, start: 0.0, end: 47.0 }, Part { src: 1, start: 12.0, end: 60.0 }]);
        // a section across the stitch
        assert_eq!(t.parts_for(40.0, 50.0), vec![Part { src: 0, start: 40.0, end: 47.0 }, Part { src: 1, start: 12.0, end: 15.0 }]);
        assert_eq!(t.locate(50.0), Some((1, 15.0)));
        assert!(t.edl().starts_with("edl://%1%a,0.000000,47.000000;%1%b,12.000000,48.000000"));
    }

    #[test]
    fn shift_and_remove() {
        let mut t = Timeline::default();
        t.clips.push(clip("a", 60.0, 0.0, Placement::BackToBack));
        t.clips.push(clip("b", 60.0, 35.0, Placement::Matched { score: 0.0 }));
        t.clips.push(clip("c", 60.0, 70.0, Placement::Matched { score: 0.0 }));
        t.normalize();
        t.auto_stitch(0);
        t.auto_stitch(1);
        let before = t.stitches[1] - t.clips[2].offset;
        t.shift_from(1, 0.5);
        assert_eq!(t.clips[1].offset, 35.5);
        assert_eq!(t.clips[2].offset, 70.5);
        // the later join keeps its place relative to clip c
        assert_eq!(t.stitches[1] - t.clips[2].offset, before);
        assert_eq!(t.clips[1].placed, Placement::Manual);
        // removing b: c (at 70.5) no longer overlaps a (ends at 60) -> pulled back to back
        t.remove(1);
        assert_eq!(t.clips.len(), 2);
        assert_eq!(t.clips[1].offset, 60.0);
        assert_eq!(t.stitches, vec![60.0]);
        // removing the first clip re-bases the timeline at 0
        t.remove(0);
        assert_eq!(t.clips[0].offset, 0.0);
        assert!(t.stitches.is_empty());
    }

    #[test]
    fn back_to_back() {
        let mut t = Timeline::default();
        t.clips.push(clip("a", 10.0, 0.0, Placement::BackToBack));
        t.clips.push(clip("b", 5.0, 0.0, Placement::BackToBack));
        t.normalize();
        assert_eq!(t.clips[1].offset, 10.0);
        assert_eq!(t.stitches, vec![10.0]);
        assert_eq!(t.duration(), 15.0);
        assert_eq!(t.parts_for(8.0, 12.0), vec![Part { src: 0, start: 8.0, end: 10.0 }, Part { src: 1, start: 0.0, end: 2.0 }]);
    }
}
