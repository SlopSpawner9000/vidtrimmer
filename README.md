# vidtrimmer

A small, fast video trimmer. Open a clip, mark one or more sections, export them joined into a single file. Built for quickly cutting short game replays and sending them around. Rust, egui, libmpv and ffmpeg.

## Features

- Mark several sections on a timeline and export them joined in timeline order
- Cut modes: **Fast** (stream copy, snaps to keyframes), **Smart** (re-encodes only the head of each section), **Accurate** (full re-encode) and **Fit size** (two-pass encode under a target size, e.g. 10 MB; the **Lift all limits** toggle keeps lowering resolution, frame rate, bitrate and audio until it fits, and only fails when the size is truly impossible; **Crunch audio** squeezes audio to ~10 kbit/s mono so the video gets the bits)
- Stitch several clips into one timeline (overlapping replays are lined up automatically)
- Box, blur and crop effects
- Optional removal of chapter markers from the output
- Pick which audio tracks to keep
- Drag and drop, including on Wayland
- Headless `--export` mode for scripting

Output is written next to the source as `name_cut.mp4` and never overwrites an existing file.

## Install

Download the latest build from the [releases page](../../releases).

- **Windows:** unzip and run `vidtrimmer.exe`. libmpv and ffmpeg are bundled. Not yet tested on real Windows machines.
- **Linux:** unpack the tarball and run `./install.sh`. You need `mpv` (libmpv) and `ffmpeg` installed, e.g. `pacman -S mpv ffmpeg` or `apt install libmpv2 ffmpeg`.

On startup vidtrimmer checks for `ffmpeg` and `ffprobe` (next to the executable, then on `PATH`) and tells you what is missing.

## Keys

| Key | Action |
|---|---|
| Space | play / pause |
| I / O | mark in / out (out closes a section) |
| Left / Right | seek 1 s (Shift: 5 s) |
| , / . | step one frame |
| Home / End | jump to start / end |
| Ctrl+A | mark the whole timeline as one section |
| Del | remove selected section |
| E | export |
| Ctrl+O | open file |
| Ctrl+Z / Ctrl+Y | undo / redo |

Click a section to select it and drag its edges to adjust.

## Command line

```
vidtrimmer [FILE...]
vidtrimmer --export FILE [FILE2...] --sections A-B[,C-D...] [--mode fast|smart|accurate|fit]
           [--target-mb N] [--unrestricted] [--crunch-audio] [--strip-markers] [--audio all|none|1,2...] [--out PATH] [--no-align] ...
```

Run `vidtrimmer --help` for all options. Settings live in `~/.config/vidtrimmer/settings.toml`.

## Building

Needs Rust 1.88+, libmpv development files and ffmpeg. See [scripts/README.md](scripts/README.md) for Linux, Windows and macOS (untested) build scripts. GitHub Actions builds Linux and Windows packages, and publishes a release when a `v*` tag is pushed.
