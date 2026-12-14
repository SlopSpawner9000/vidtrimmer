// no console window for the GUI on Windows (the CLI reattaches to the parent console)
#![cfg_attr(windows, windows_subsystem = "windows")]

mod app;
mod align;
mod effects;
mod export;
mod fx_ui;
mod player;
mod probe;
mod sections;
mod settings;
mod sys;
mod timeline;
#[cfg(all(unix, not(target_os = "macos")))]
mod wayland_dnd;
/// Elsewhere winit delivers dropped files itself.
#[cfg(not(all(unix, not(target_os = "macos"))))]
mod wayland_dnd {
    pub struct DropTarget;
    impl DropTarget {
        pub fn poll(&self) -> Option<std::path::PathBuf> {
            None
        }
        pub fn hovering(&self) -> bool {
            false
        }
    }
    pub fn start(_: &eframe::CreationContext<'_>) -> Option<DropTarget> {
        None
    }
}

use std::path::PathBuf;

const USAGE: &str = "\
usage:
  vidtrimmer [FILE...]                  open the editor (several files are stitched together)
  vidtrimmer --export FILE [FILE2...] --sections A-B[,C-D...] [--mode fast|smart|accurate|fit]
             [--target-mb N] [--no-downscale] [--keep-duplicates] [--unrestricted] [--crunch-audio] [--strip-markers]
             [--audio all|none|1,2...] [--out PATH]
             [--box X,Y,W,H[,RRGGBB]]... [--blur X,Y,W,H[,STRENGTH]]... [--crop X,Y,W,H]
             [--no-align]
                                        several FILEs are stitched into one timeline
                                        (overlapping replays are lined up automatically;
                                        --no-align puts them back to back)
                                        export without the GUI (times in seconds,
                                        audio tracks numbered from 1)";

fn main() {
    sys::fix_path_env();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a.starts_with('-')) {
        // --export / --help: print to the terminal we were started from
        sys::attach_parent_console();
    }
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("{USAGE}");
        return;
    }
    if args.first().map(String::as_str) == Some("--export") {
        std::process::exit(match cli_export(&args[1..]) {
            Ok(p) => {
                println!("{}", p.display());
                0
            }
            Err(e) => {
                eprintln!("error: {e}\n\n{USAGE}");
                1
            }
        });
    }
    if let Err(msg) = sys::check_tools() {
        eprintln!("{msg}");
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("vidtrimmer: missing dependency")
            .set_description(msg)
            .show();
        std::process::exit(1);
    }
    let files: Vec<PathBuf> = args.into_iter().filter(|a| !a.starts_with("--")).map(PathBuf::from).collect();

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("vidtrimmer")
            .with_app_id("vidtrimmer")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([520.0, 360.0])
            .with_drag_and_drop(true)
            .with_icon(std::sync::Arc::new(eframe::egui::IconData {
                // 64x64 RGBA, rendered from assets/vidtrimmer.svg by install.sh's --icons step
                rgba: include_bytes!("../assets/icon-64.rgba").to_vec(),
                width: 64,
                height: 64,
            })),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    if let Err(e) = eframe::run_native(
        "vidtrimmer",
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, files)))),
    ) {
        eprintln!("vidtrimmer: {e}");
        std::process::exit(1);
    }
}

fn cli_export(args: &[String]) -> Result<PathBuf, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut no_align = false;
    let mut secs = None;
    let mut mode = None;
    let mut out = None;
    let mut audio = None;
    let mut target_mb = None;
    let mut no_downscale = false;
    let mut keep_duplicates = false;
    let mut unrestricted = false;
    let mut crunch_audio = false;
    let mut strip_markers = false;
    let mut effects = effects::Effects::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sections" => secs = it.next().cloned(),
            "--mode" => mode = it.next().cloned(),
            "--out" => out = it.next().map(PathBuf::from),
            "--audio" => audio = it.next().cloned(),
            "--target-mb" => {
                let v = it.next().ok_or("--target-mb needs a value")?;
                target_mb = Some(v.parse::<f64>().map_err(|_| format!("bad --target-mb {v}"))?);
            }
            "--no-downscale" => no_downscale = true,
            "--keep-duplicates" => keep_duplicates = true,
            "--unrestricted" => unrestricted = true,
            "--crunch-audio" => crunch_audio = true,
            "--strip-markers" => strip_markers = true,
            "--box" | "--blur" | "--crop" => {
                let v = it.next().ok_or_else(|| format!("{a} needs X,Y,W,H"))?;
                let (rect, extra) = parse_rect(v)?;
                match a.as_str() {
                    "--box" => {
                        let color = match extra {
                            Some(hex) => parse_hex_color(hex)?,
                            None => effects::DEFAULT_BOX_COLOR,
                        };
                        effects.regions.push(effects::Region { kind: effects::RegionKind::Box { color }, rect });
                    }
                    "--blur" => {
                        let strength = match extra {
                            Some(v) => v.parse::<f32>().map_err(|_| format!("bad blur strength {v}"))?,
                            None => effects::DEFAULT_BLUR,
                        };
                        effects.regions.push(effects::Region { kind: effects::RegionKind::Blur { strength }, rect });
                    }
                    _ => effects.crop = Some(rect),
                }
            }
            "--no-align" => no_align = true,
            s if !s.starts_with("--") => files.push(PathBuf::from(s)),
            s => return Err(format!("unknown argument {s}")),
        }
    }
    if files.is_empty() {
        return Err("missing FILE".into());
    }
    let mut settings = settings::Settings::load();
    if let Some(m) = mode {
        settings.cut_mode = match m.as_str() {
            "fast" => settings::CutMode::Fast,
            "smart" => settings::CutMode::Smart,
            "accurate" => settings::CutMode::Accurate,
            "fit" => settings::CutMode::FitSize,
            _ => return Err(format!("unknown mode {m}")),
        };
    }
    let sources = files.iter().map(|f| timeline::load_source(f)).collect::<Result<Vec<_>, _>>()?;
    let tl = if sources.len() == 1 {
        timeline::Timeline::single(sources.into_iter().next().unwrap())
    } else {
        let tl = timeline::assemble(sources, !no_align, |m| eprintln!("{m}"));
        for (i, c) in tl.clips.iter().enumerate() {
            eprintln!(
                "  clip {}: {} at {:.3}s{}",
                i + 1,
                c.src.path.display(),
                c.offset,
                tl.stitches.get(i).map(|s| format!(", switches to next at {s:.3}s")).unwrap_or_default()
            );
        }
        tl
    };
    export::check_compatible(&tl.clips.iter().map(|c| c.src.clone()).collect::<Vec<_>>())?;
    let info = tl.clips[0].src.info.clone();
    let total = tl.duration();
    let mut list = sections::Sections::default();
    for part in secs.ok_or("missing --sections")?.split(',') {
        let (a, b) = part.split_once('-').ok_or_else(|| format!("bad section {part}"))?;
        let a: f64 = a.trim().parse().map_err(|_| format!("bad time {a}"))?;
        let b: f64 = b.trim().parse().map_err(|_| format!("bad time {b}"))?;
        list.mark_in(a.clamp(0.0, total));
        if !list.mark_out(b.clamp(0.0, total)) {
            return Err(format!("section {part} is too short"));
        }
    }
    let audio_tracks: Vec<usize> = match audio.as_deref() {
        None | Some("all") => (0..info.audio.len()).collect(),
        Some("none") => vec![],
        Some(list) => list
            .split(',')
            .map(|n| match n.trim().parse::<usize>() {
                Ok(n) if (1..=info.audio.len()).contains(&n) => Ok(n - 1),
                _ => Err(format!("bad audio track {n:?} (file has {})", info.audio.len())),
            })
            .collect::<Result<_, _>>()?,
    };
    let output = out.unwrap_or_else(|| export::output_path(&files[0], &settings, settings.cut_mode, &info, &effects));
    let parts = list.list().iter().flat_map(|s| tl.parts_for(s.start, s.end)).collect();
    let job = export::Job {
        sources: tl.clips.into_iter().map(|c| c.src).collect(),
        parts,
        output,
        mode: settings.cut_mode,
        crf: settings.crf,
        preset: settings.preset.clone(),
        audio_tracks,
        target_bytes: (target_mb.unwrap_or(settings.target_mb) * 1e6) as u64,
        allow_downscale: settings.allow_downscale && !no_downscale,
        unrestricted: settings.unrestricted || unrestricted,
        keep_closest: settings.keep_closest,
        strip_markers: settings.strip_markers || strip_markers,
        crunch_audio: settings.crunch_audio || crunch_audio,
        drop_duplicates: settings.drop_duplicates && !keep_duplicates,
        effects,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    std::thread::spawn(move || export::run(job, tx, cancel));
    for msg in rx {
        match msg {
            export::Msg::Progress { frac, stage } => eprint!("\r{:>3.0}% {stage:<40}", frac * 100.0),
            export::Msg::Done(res) => {
                eprintln!();
                return res;
            }
        }
    }
    Err("export thread stopped unexpectedly".into())
}

/// "X,Y,W,H[,extra]" in source pixels.
fn parse_rect(v: &str) -> Result<(eframe::egui::Rect, Option<&str>), String> {
    let parts: Vec<&str> = v.split(',').map(str::trim).collect();
    if parts.len() < 4 || parts.len() > 5 {
        return Err(format!("expected X,Y,W,H[,extra], got {v:?}"));
    }
    let n = |s: &str| s.parse::<f32>().map_err(|_| format!("bad number {s:?} in {v:?}"));
    let (x, y, w, h) = (n(parts[0])?, n(parts[1])?, n(parts[2])?, n(parts[3])?);
    if w < effects::MIN_SIZE || h < effects::MIN_SIZE {
        return Err(format!("region {v:?} is too small"));
    }
    let rect = eframe::egui::Rect::from_min_size(eframe::egui::pos2(x, y), eframe::egui::vec2(w, h));
    Ok((rect, parts.get(4).copied()))
}

fn parse_hex_color(s: &str) -> Result<[u8; 3], String> {
    let h = s.trim_start_matches('#');
    if h.len() != 6 {
        return Err(format!("colour must be RRGGBB, got {s:?}"));
    }
    let c = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).map_err(|_| format!("bad colour {s:?}"));
    Ok([c(0)?, c(2)?, c(4)?])
}
