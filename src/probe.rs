//! Media inspection via ffprobe.

use std::path::Path;
use crate::sys;

#[derive(Clone, Debug, Default)]
pub struct MediaInfo {
    pub duration: f64,
    /// container start_time; ffprobe frame times are offset by this
    pub start_time: f64,
    pub vcodec: Option<String>,
    pub pix_fmt: Option<String>,
    pub width: u32,
    pub height: u32,
    /// source video bitrate in kbit/s (0 = unknown); falls back to the whole file's bitrate
    pub video_kbps: f64,
    pub fps: f64,
    /// B-frame reorder delay (frames); stream-copy cuts overshoot by this much
    pub reorder: u32,
    pub audio: Vec<AudioTrack>,
}

#[derive(Clone, Debug, Default)]
pub struct AudioTrack {
    pub codec: String,
    pub channels: u32,
    pub title: Option<String>,
    pub language: Option<String>,
}

impl AudioTrack {
    /// e.g. "opus 2ch · Game audio (eng)"
    pub fn label(&self) -> String {
        let mut s = format!("{} {}ch", self.codec, self.channels);
        match (&self.title, &self.language) {
            (Some(t), Some(l)) => s.push_str(&format!(" · {t} ({l})")),
            (Some(t), None) => s.push_str(&format!(" · {t}")),
            (None, Some(l)) => s.push_str(&format!(" · {l}")),
            (None, None) => {}
        }
        s
    }
}

impl MediaInfo {
    pub fn has_video(&self) -> bool {
        self.vcodec.is_some()
    }
}

fn ffprobe(args: &[&str], path: &Path) -> Result<String, String> {
    let out = sys::command("ffprobe")
        .args(["-v", "error"])
        .args(args)
        .arg(path)
        .output()
        .map_err(|e| format!("could not run ffprobe: {e}"))?;
    if !out.status.success() {
        return Err(format!("ffprobe failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn parse_rate(s: &str) -> f64 {
    match s.split_once('/') {
        Some((n, d)) => {
            let (n, d) = (n.parse::<f64>().unwrap_or(0.0), d.parse::<f64>().unwrap_or(1.0));
            if d > 0.0 { n / d } else { 0.0 }
        }
        None => s.parse().unwrap_or(0.0),
    }
}

pub fn probe(path: &Path) -> Result<MediaInfo, String> {
    // one "key=value" per line, streams separated by [STREAM] blocks
    let out = ffprobe(
        &[
            "-show_entries",
            "format=duration,start_time,bit_rate:stream=codec_type,codec_name,pix_fmt,width,height,bit_rate,avg_frame_rate,r_frame_rate,has_b_frames,channels:stream_tags=title,language:stream_disposition=attached_pic",
            "-of",
            "default=noprint_wrappers=0",
        ],
        path,
    )?;
    let mut info = MediaInfo::default();
    let mut format_kbps = 0.0;
    let mut cur: Vec<(String, String)> = Vec::new();
    let flush = |cur: &mut Vec<(String, String)>, info: &mut MediaInfo| {
        let get = |k: &str| cur.iter().find(|(a, _)| a == k).map(|(_, v)| v.clone());
        let attached = get("DISPOSITION:attached_pic").as_deref() == Some("1");
        match get("codec_type").as_deref() {
            Some("video") if info.vcodec.is_none() && !attached => {
                info.vcodec = get("codec_name");
                info.pix_fmt = get("pix_fmt");
                info.width = get("width").and_then(|v| v.parse().ok()).unwrap_or(0);
                info.height = get("height").and_then(|v| v.parse().ok()).unwrap_or(0);
                info.video_kbps = get("bit_rate").and_then(|v| v.parse::<f64>().ok()).map(|b| b / 1000.0).unwrap_or(0.0);
                let avg = get("avg_frame_rate").map(|s| parse_rate(&s)).unwrap_or(0.0);
                let r = get("r_frame_rate").map(|s| parse_rate(&s)).unwrap_or(0.0);
                info.fps = if avg > 0.0 { avg } else { r };
                info.reorder = get("has_b_frames").and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            Some("audio") => {
                let tag = |k: &str| get(&format!("TAG:{k}")).filter(|v| !v.trim().is_empty() && v != "und");
                info.audio.push(AudioTrack {
                    codec: get("codec_name").unwrap_or_default(),
                    channels: get("channels").and_then(|v| v.parse().ok()).unwrap_or(0),
                    title: tag("title"),
                    language: tag("language"),
                });
            }
            _ => {}
        }
        cur.clear();
    };
    for line in out.lines() {
        let line = line.trim();
        if line == "[STREAM]" || line == "[FORMAT]" {
            cur.clear();
        } else if line == "[/STREAM]" {
            flush(&mut cur, &mut info);
        } else if line == "[/FORMAT]" {
            if let Some((_, v)) = cur.iter().find(|(k, _)| k == "duration") {
                info.duration = v.parse().unwrap_or(0.0);
            }
            if let Some((_, v)) = cur.iter().find(|(k, _)| k == "start_time") {
                info.start_time = v.parse().unwrap_or(0.0);
            }
            if let Some((_, v)) = cur.iter().find(|(k, _)| k == "bit_rate") {
                format_kbps = v.parse::<f64>().map(|b| b / 1000.0).unwrap_or(0.0);
            }
            cur.clear();
        } else if let Some((k, v)) = line.split_once('=') {
            cur.push((k.to_string(), v.to_string()));
        }
    }
    if info.duration <= 0.0 {
        return Err("could not determine media duration".into());
    }
    if info.has_video() && info.video_kbps <= 0.0 {
        // e.g. MKV has no per-stream bitrate; the whole file's is a slight overestimate
        info.video_kbps = format_kbps;
    }
    Ok(info)
}

/// Presentation times (seconds, relative to file start) of all video keyframes, sorted.
pub fn keyframes(path: &Path, start_time: f64) -> Result<Vec<f64>, String> {
    let out = ffprobe(
        &[
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "frame=pts_time,best_effort_timestamp_time",
            "-of",
            "csv=p=0",
        ],
        path,
    )?;
    let mut kfs: Vec<f64> = out
        .lines()
        .filter_map(|l| l.split(',').find_map(|v| v.trim().parse::<f64>().ok()))
        .map(|t| (t - start_time).max(0.0))
        .collect();
    kfs.sort_by(f64::total_cmp);
    kfs.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
    Ok(kfs)
}

/// Frames per second that actually change. Games recorded at a fixed 60 fps but rendering at
/// 10-40 fps produce runs of identical frames; ffmpeg's mpdecimate drops those, and we count
/// what's left.
pub fn unique_fps(path: &Path, duration: f64) -> Result<f64, String> {
    if duration <= 0.0 {
        return Err("unknown duration".into());
    }
    let out = sys::command("ffmpeg")
        .args(["-hide_banner", "-nostdin", "-v", "error", "-nostats", "-i"])
        .arg(path)
        .args(["-map", "0:v:0", "-an", "-sn", "-dn", "-vf", "mpdecimate", "-f", "null", "-", "-progress", "pipe:1"])
        .output()
        .map_err(|e| format!("could not run ffmpeg: {e}"))?;
    let frames = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("frame="))
        .filter_map(|v| v.trim().parse::<f64>().ok())
        .next_back()
        .ok_or("could not count frames")?;
    Ok(frames / duration)
}

/// Last keyframe at or before `t` (fast-mode start snapping).
pub fn kf_at_or_before(kfs: &[f64], t: f64) -> f64 {
    let i = kfs.partition_point(|&k| k <= t + 1e-4);
    if i == 0 { 0.0 } else { kfs[i - 1] }
}

/// First keyframe at or after `t`.
pub fn kf_at_or_after(kfs: &[f64], t: f64) -> Option<f64> {
    let i = kfs.partition_point(|&k| k < t - 1e-4);
    kfs.get(i).copied()
}
