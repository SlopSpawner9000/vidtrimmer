use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CutMode {
    /// Stream copy, sections start on the keyframe at/before the in point. Near-instant.
    Fast,
    /// Re-encode only from the in point up to the next keyframe, copy the rest. Audio re-encoded.
    Smart,
    /// Re-encode everything. Exact, slowest.
    Accurate,
}

impl CutMode {
    pub const ALL: [CutMode; 3] = [CutMode::Fast, CutMode::Smart, CutMode::Accurate];

    pub fn label(self) -> &'static str {
        match self {
            CutMode::Fast => "Fast (keyframe, no re-encode)",
            CutMode::Smart => "Smart (re-encode cut edges)",
            CutMode::Accurate => "Accurate (full re-encode)",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            CutMode::Fast => "fast",
            CutMode::Smart => "smart",
            CutMode::Accurate => "accurate",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub cut_mode: CutMode,
    /// x264 CRF used whenever video gets re-encoded.
    pub crf: u8,
    /// x264 preset used whenever video gets re-encoded.
    pub preset: String,
    /// Empty = next to the source file.
    pub output_dir: String,
    pub suffix: String,
    pub copy_to_clipboard: bool,
    pub hwdec: bool,
    pub volume: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            cut_mode: CutMode::Fast,
            crf: 20,
            preset: "veryfast".into(),
            output_dir: String::new(),
            suffix: "_cut".into(),
            copy_to_clipboard: false,
            hwdec: true,
            volume: 70.0,
        }
    }
}

pub const PRESETS: [&str; 6] = ["ultrafast", "superfast", "veryfast", "faster", "fast", "medium"];

impl Settings {
    fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("vidtrimmer").join("settings.toml"))
    }

    pub fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| toml::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(s) = toml::to_string_pretty(self) {
            let _ = std::fs::write(path, s);
        }
    }
}
