//! Find where a later clip starts relative to an earlier one by comparing their pictures.
//!
//! Both clips are decoded as tiny greyscale thumbnails on a common frame grid; for every candidate
//! offset the overlapping thumbnails are compared and the offset with the smallest mean
//! difference wins, provided it stands out clearly from the other candidates.

use crate::export::Source;
use crate::sys;
use crate::timeline;
use std::io::Read;
use std::path::Path;

const W: usize = 32;
const H: usize = 18;
const PX: usize = W * H;
/// at most this many frame pairs are compared per candidate offset
const MAX_PAIRS: usize = 400;
/// overlaps shorter than this aren't trusted
const MIN_OVERLAP_S: f64 = 1.0;
/// search this far either side of the filename estimate
const WINDOW_S: f64 = 6.0;
/// accept only if the best mean difference (0-255) is below this...
const MAX_SCORE: f32 = 14.0;
/// ...and clearly better than a typical wrong offset
const MAX_RATIO: f32 = 0.6;

pub struct Aligned {
    /// where the later clip's t=0 sits in the earlier clip's time
    pub offset: f64,
    pub score: f32,
}

/// Decode `path` from `start` for `dur` seconds as W×H greyscale frames at `fps`.
fn thumbs(path: &Path, start: f64, dur: f64, fps: f64) -> Result<Vec<u8>, String> {
    let mut child = sys::command("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-v", "error", "-ss", &format!("{:.6}", start.max(0.0)), "-t", &format!("{:.6}", dur.max(0.0)), "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf"])
        .arg(format!("fps={fps:.6},scale={W}:{H}:flags=area,format=gray"))
        .args(["-f", "rawvideo", "-"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run ffmpeg: {e}"))?;
    let mut buf = Vec::new();
    child.stdout.take().unwrap().read_to_end(&mut buf).map_err(|e| e.to_string())?;
    child.wait().map_err(|e| e.to_string())?;
    buf.truncate(buf.len() / PX * PX);
    Ok(buf)
}

/// Mean absolute difference between frame `i` of `a` and frame `j` of `b`.
fn frame_diff(a: &[u8], i: usize, b: &[u8], j: usize) -> u32 {
    let fa = &a[i * PX..(i + 1) * PX];
    let fb = &b[j * PX..(j + 1) * PX];
    fa.iter().zip(fb).map(|(x, y)| x.abs_diff(*y) as u32).sum()
}

/// Best frame shift `d` (b frame j shows a frame j + d) within `d_range`, needing `min_pairs`
/// overlapping frames. Returns (d, mean difference per pixel, median over all candidates).
fn best_shift(a: &[u8], b: &[u8], d_range: std::ops::RangeInclusive<i64>, min_pairs: usize) -> Option<(i64, f32, f32)> {
    let (na, nb) = ((a.len() / PX) as i64, (b.len() / PX) as i64);
    let mut scores: Vec<(i64, f32)> = Vec::new();
    for d in d_range {
        // a index i = j + d, both in range
        let j0 = 0.max(-d);
        let j1 = nb.min(na - d);
        let pairs = j1 - j0;
        if pairs < min_pairs as i64 {
            continue;
        }
        let step = ((pairs as usize) / MAX_PAIRS).max(1) as i64;
        let (mut sum, mut n) = (0u64, 0u64);
        let mut j = j0;
        while j < j1 {
            sum += frame_diff(a, (j + d) as usize, b, j as usize) as u64;
            n += 1;
            j += step;
        }
        scores.push((d, sum as f32 / (n as f32 * PX as f32)));
    }
    let best = *scores.iter().min_by(|x, y| x.1.total_cmp(&y.1))?;
    let mut v: Vec<f32> = scores.iter().map(|s| s.1).collect();
    v.sort_by(f32::total_cmp);
    let median = v[v.len() / 2];
    Some((best.0, best.1, median))
}

/// Align `b` (later clip) against `a`. `None` = no convincing overlap (place back to back).
pub fn align(a: &Source, b: &Source) -> Result<Option<Aligned>, String> {
    let (da, db) = (a.info.duration, b.info.duration);
    let fps = if a.info.fps > 0.0 { a.info.fps.min(60.0) } else { 30.0 };
    // estimate from the recorder's file names (end times): b starts at end_b - db
    let named = timeline::time_from_name(&a.path).zip(timeline::time_from_name(&b.path));
    let est = named.map(|(ea, eb)| (eb - db) - (ea - da));
    let (lo, hi) = match est {
        // names say the clips are further apart than they are long: nothing to match
        Some(e) if e > da + WINDOW_S || e + db < -WINDOW_S => return Ok(None),
        Some(e) => ((e - WINDOW_S).max(-db + MIN_OVERLAP_S), (e + WINDOW_S).min(da - MIN_OVERLAP_S)),
        // no names: any overlap where b starts inside a
        None => (0.0, da - MIN_OVERLAP_S),
    };
    if hi <= lo {
        return Ok(None);
    }
    // decode only what can overlap: a from lo, b up to (da - lo)
    let a_start = lo.max(0.0);
    let b_len = (da - lo).min(db);
    let ta = thumbs(&a.path, a_start, da - a_start, fps)?;
    let tb = thumbs(&b.path, 0.0, b_len, fps)?;
    if ta.is_empty() || tb.is_empty() {
        return Ok(None);
    }
    // shift d in frames of the a-thumbnail grid: b frame j == a-thumb frame j + d,
    // i.e. b's t=0 at a time a_start + d / fps
    let to_d = |t: f64| ((t - a_start) * fps).round() as i64;
    let min_pairs = (MIN_OVERLAP_S * fps) as usize;
    let Some((d, score, median)) = best_shift(&ta, &tb, to_d(lo)..=to_d(hi), min_pairs) else { return Ok(None) };
    if score > MAX_SCORE || score > median * MAX_RATIO {
        return Ok(None);
    }
    Ok(Some(Aligned { offset: a_start + d as f64 / fps, score }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// deterministic "video": frame k is a noise pattern seeded by k
    fn synth(frames: std::ops::Range<u32>) -> Vec<u8> {
        let mut out = Vec::new();
        for k in frames {
            let mut x = k.wrapping_mul(2654435761).wrapping_add(12345);
            for _ in 0..PX {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                out.push((x & 0xff) as u8);
            }
        }
        out
    }

    #[test]
    fn finds_shift() {
        // a shows frames 0..300, b shows frames 180..400 -> b frame 0 == a frame 180
        let a = synth(0..300);
        let b = synth(180..400);
        let (d, score, median) = best_shift(&a, &b, 0..=290, 30).unwrap();
        assert_eq!(d, 180);
        assert!(score < 0.5 && median > 50.0, "{score} {median}");
    }

    #[test]
    fn unrelated_has_no_clear_winner() {
        let a = synth(0..300);
        let b = synth(1000..1200);
        let (_, score, median) = best_shift(&a, &b, 0..=290, 30).unwrap();
        assert!(score > median * MAX_RATIO || score > MAX_SCORE);
    }
}
