# Build scripts

| Platform | Check dependencies | Build + package | Tested |
|---|---|---|---|
| Linux | `scripts/check-deps.sh` | `scripts/build-linux.sh [--install]` | yes (CachyOS / Hyprland) |
| Windows | `scripts\check-deps.ps1` | `scripts\build-windows.ps1 [-BundleFfmpeg]` | not yet |
| macOS | `scripts/check-deps.sh` | `scripts/build-macos.sh` | no (written without a Mac) |

All builds need Rust 1.88 or newer, libmpv (development files) and, at runtime, `ffmpeg` + `ffprobe`.
The check scripts print the install command for anything missing.

## Linux

```bash
scripts/build-linux.sh --install
```

This builds a release binary and packs `dist/vidtrimmer-<ver>-linux-<arch>.tar.gz`. With `--install`
it also installs for the current user (binary, icons, launcher entry), the same as `./install.sh`.

## Windows

1. Install Rust (`winget install Rustlang.Rustup`) and the Visual Studio C++ Build Tools.
2. Install ffmpeg: `winget install Gyan.FFmpeg`.
3. Download `mpv-dev-x86_64-*.7z` from
   <https://sourceforge.net/projects/mpv-player-windows/files/libmpv/> and extract it to `deps\mpv`,
   or drop the archive into `deps\` and the build script extracts it (Windows 11).
4. Run:

   ```powershell
   powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1
   ```

The script generates `mpv.lib` from `libmpv-2.dll` (the MSVC linker needs it), builds, and packs
`dist\vidtrimmer-<ver>-windows-x64\` with `libmpv-2.dll` next to the exe. Add `-BundleFfmpeg` to copy
ffmpeg/ffprobe into the package as well.

## macOS (untested)

```bash
xcode-select --install
brew install rust mpv ffmpeg librsvg
scripts/build-macos.sh
```

This produces `dist/vidtrimmer.app` (ad-hoc signed). It links against Homebrew's libmpv, so keep mpv
and ffmpeg installed. Opening a file by double-clicking it in Finder isn't supported yet; use drag &
drop or Cmd+O instead.
