# Build vidtrimmer on Windows and package it into dist\.
#
#   powershell -ExecutionPolicy Bypass -File scripts\build-windows.ps1 [-MpvDir C:\path\to\mpv-dev] [-BundleFfmpeg]
#
# Needs libmpv: extract mpv-dev-x86_64-*.7z (https://sourceforge.net/projects/mpv-player-windows/files/libmpv/)
# into deps\mpv, or pass -MpvDir. With the MSVC toolchain an import library (mpv.lib) is generated
# from the DLL automatically.
#
# Result: dist\vidtrimmer-<ver>-windows-x64\ (vidtrimmer.exe + libmpv-2.dll [+ ffmpeg]) and a .zip of it.
param(
    [string]$MpvDir = "",
    # copy ffmpeg.exe + ffprobe.exe from PATH into the package so it runs on machines without ffmpeg
    [switch]$BundleFfmpeg
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $PSScriptRoot
Set-Location $Root

if (-not $MpvDir) {
    if ($env:MPV_DIR) { $MpvDir = $env:MPV_DIR } else { $MpvDir = Join-Path $Root "deps\mpv" }
}

# convenience: unpack a downloaded mpv-dev archive dropped into deps\
if (-not (Test-Path $MpvDir)) {
    $archive = Get-ChildItem (Join-Path $Root "deps") -Filter "mpv-dev-*" -ErrorAction SilentlyContinue |
        Where-Object { $_.Extension -in ".7z", ".zip" } | Select-Object -First 1
    if ($archive) {
        Write-Host "extracting $($archive.Name) -> $MpvDir"
        New-Item -ItemType Directory -Force $MpvDir | Out-Null
        # Windows 11's tar (libarchive) reads .7z and .zip
        tar -xf $archive.FullName -C $MpvDir
        if ($LASTEXITCODE -ne 0) { throw "could not extract $($archive.Name); extract it into $MpvDir manually (7-Zip)" }
    }
}

& (Join-Path $PSScriptRoot "check-deps.ps1") -MpvDir $MpvDir
if ($LASTEXITCODE -ne 0) {
    Write-Host ""
    Write-Host "fix the missing dependencies above, then rerun" -ForegroundColor Red
    exit 1
}
Write-Host ""

$MpvDir = (Resolve-Path $MpvDir).Path
$dll = Get-ChildItem $MpvDir -Filter "*mpv-2.dll" | Select-Object -First 1
$rustHost = ((rustc -vV) | Where-Object { $_ -like "host:*" }) -replace "host:\s*", ""

# --- MSVC needs an import library; generate mpv.lib from the DLL's exports ---
if ($rustHost -like "*msvc*" -and -not (Test-Path (Join-Path $MpvDir "mpv.lib"))) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $toolsBin = Get-ChildItem (Join-Path $vs "VC\Tools\MSVC") -Directory | Sort-Object Name | Select-Object -Last 1
    $bin = Join-Path $toolsBin.FullName "bin\Hostx64\x64"
    $dumpbin = Join-Path $bin "dumpbin.exe"
    $libexe = Join-Path $bin "lib.exe"
    if (-not (Test-Path $dumpbin) -or -not (Test-Path $libexe)) { throw "dumpbin.exe/lib.exe not found in $bin" }

    Write-Host "generating mpv.lib from $($dll.Name)"
    $exports = & $dumpbin /nologo /exports $dll.FullName
    # export table rows look like:  "    1    0 00012345 mpv_abort_async_command"
    $names = $exports | ForEach-Object {
        if ($_ -match '^\s+\d+\s+[0-9A-Fa-f]+\s+[0-9A-Fa-f]+\s+(\S+)') { $Matches[1] }
    }
    if (-not $names) { throw "no exports found in $($dll.Name)" }
    $def = Join-Path $MpvDir "mpv.def"
    @("LIBRARY $($dll.Name)", "EXPORTS") + $names | Set-Content -Encoding ascii $def
    & $libexe /nologo "/def:$def" "/name:$($dll.Name)" /machine:x64 "/out:$(Join-Path $MpvDir 'mpv.lib')" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "lib.exe failed to create mpv.lib" }
}

# --- build ---
$prevFlags = $env:RUSTFLAGS
$env:RUSTFLAGS = "-L native=$MpvDir $prevFlags".Trim()
try {
    cargo build --release
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
} finally {
    $env:RUSTFLAGS = $prevFlags
}

# --- package ---
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$name = "vidtrimmer-$version-windows-x64"
$out = Join-Path $Root "dist\$name"
if (Test-Path $out) { Remove-Item -Recurse -Force $out }
New-Item -ItemType Directory -Force $out | Out-Null

Copy-Item "target\release\vidtrimmer.exe" $out
Copy-Item $dll.FullName $out   # must sit next to the exe

if ($BundleFfmpeg) {
    foreach ($tool in @("ffmpeg", "ffprobe")) {
        $src = (Get-Command $tool).Source
        Copy-Item $src $out
        # shared ffmpeg builds need their DLLs as well
        Get-ChildItem (Split-Path $src) -Filter "*.dll" -ErrorAction SilentlyContinue | Copy-Item -Destination $out
    }
}

$zip = "$out.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path "$out\*" -DestinationPath $zip

Write-Host ""
Write-Host "built:    target\release\vidtrimmer.exe"
Write-Host "packaged: dist\$name\  and  dist\$name.zip"
if (-not $BundleFfmpeg) {
    Write-Host "          ffmpeg + ffprobe must be on PATH where it runs (or rerun with -BundleFfmpeg)"
}
