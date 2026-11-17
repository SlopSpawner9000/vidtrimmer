# Check build + runtime dependencies for vidtrimmer on Windows.
# Exit code 0 = everything required is present, 1 = something required is missing.
#
#   powershell -ExecutionPolicy Bypass -File scripts\check-deps.ps1 [-MpvDir C:\path\to\mpv-dev]
#
# Works with Windows PowerShell 5.1 and PowerShell 7.
param(
    # folder containing libmpv-2.dll (from the mpv-dev-x86_64 archive); default: deps\mpv or $env:MPV_DIR
    [string]$MpvDir = ""
)

$ErrorActionPreference = "Continue"
$MinRust = [version]"1.88.0"
$Root = Split-Path -Parent $PSScriptRoot
$script:Missing = $false

function Ok($msg)   { Write-Host "  ok    " -ForegroundColor Green -NoNewline; Write-Host $msg }
function Warn($msg) { Write-Host "  warn  " -ForegroundColor Yellow -NoNewline; Write-Host $msg }
function Fail($msg) { Write-Host "  fail  " -ForegroundColor Red -NoNewline; Write-Host $msg; $script:Missing = $true }
function Hint($msg) { Write-Host "        $msg" -ForegroundColor DarkGray }
function Have($cmd) { return [bool](Get-Command $cmd -ErrorAction SilentlyContinue) }

if (-not $MpvDir) {
    if ($env:MPV_DIR) { $MpvDir = $env:MPV_DIR } else { $MpvDir = Join-Path $Root "deps\mpv" }
}

Write-Host "vidtrimmer dependency check (Windows)"
Write-Host ""
Write-Host "build:"

# --- rust ---
$rustHost = ""
if ((Have cargo) -and (Have rustc)) {
    $rv = ((rustc --version) -split " ")[1]
    $rvClean = ($rv -split "-")[0]
    if ([version]$rvClean -ge $MinRust) { Ok "rust $rv" } else {
        Fail "rust $rv is too old (need >= $MinRust)"
        Hint "rustup update"
    }
    $rustHost = ((rustc -vV) | Where-Object { $_ -like "host:*" }) -replace "host:\s*", ""
} else {
    Fail "rust toolchain (cargo + rustc) not found"
    Hint "winget install Rustlang.Rustup   then: rustup default stable"
}

# --- C++ build tools (MSVC toolchain only) ---
if ($rustHost -like "*msvc*") {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = $null
    if (Test-Path $vswhere) {
        $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    }
    if ($vs) { Ok "MSVC build tools ($vs)" } else {
        Fail "Visual Studio C++ build tools not found (needed by the msvc rust toolchain)"
        Hint "winget install Microsoft.VisualStudio.2022.BuildTools --override `"--add Microsoft.VisualStudio.Workload.VCTools --includeRecommended --passive`""
    }
} elseif ($rustHost) {
    Ok "rust host $rustHost (GNU toolchain: links libmpv.dll.a directly)"
}

# --- libmpv ---
$dll = $null
foreach ($name in @("libmpv-2.dll", "mpv-2.dll")) {
    $p = Join-Path $MpvDir $name
    if (Test-Path $p) { $dll = $p; break }
}
if ($dll) {
    Ok "libmpv: $dll"
    $lib = Join-Path $MpvDir "mpv.lib"
    $dlla = Join-Path $MpvDir "libmpv.dll.a"
    if ($rustHost -like "*msvc*") {
        if (Test-Path $lib) { Ok "import library mpv.lib" } else {
            Warn "mpv.lib missing: build-windows.ps1 will generate it from the DLL"
        }
    } elseif (-not (Test-Path $dlla)) {
        Warn "libmpv.dll.a missing (needed by the GNU toolchain); use the full mpv-dev archive"
    }
} else {
    Fail "libmpv not found in $MpvDir"
    Hint "download mpv-dev-x86_64-<date>-git-<hash>.7z from"
    Hint "  https://sourceforge.net/projects/mpv-player-windows/files/libmpv/"
    Hint "and extract it into $MpvDir  (or pass -MpvDir / set MPV_DIR)"
}

Write-Host ""
Write-Host "runtime:"
foreach ($tool in @("ffmpeg", "ffprobe")) {
    if (Have $tool) {
        $v = ((& $tool -version 2>$null | Select-Object -First 1) -split " ")[2]
        Ok "$tool ($v)"
    } else {
        Fail "$tool not found on PATH"
        Hint "winget install Gyan.FFmpeg   (then open a new terminal)"
        Hint "or put ffmpeg.exe + ffprobe.exe next to vidtrimmer.exe"
    }
}

Write-Host ""
if ($script:Missing) {
    Write-Host "missing required dependencies (see above)" -ForegroundColor Red
    exit 1
}
Write-Host "all required dependencies found" -ForegroundColor Green
exit 0
