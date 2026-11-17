#!/usr/bin/env bash
# Check build + runtime dependencies for vidtrimmer on Linux and macOS.
# Exit code 0 = everything required is present, 1 = something required is missing.
set -uo pipefail

MIN_RUST="1.88"
missing=0

if [[ -t 1 ]]; then
    G=$'\e[32m' Y=$'\e[33m' R=$'\e[31m' D=$'\e[2m' N=$'\e[0m'
else
    G='' Y='' R='' D='' N=''
fi
ok()   { printf '  %sok%s    %s\n' "$G" "$N" "$*"; }
warn() { printf '  %swarn%s  %s\n' "$Y" "$N" "$*"; }
fail() { printf '  %sfail%s  %s\n' "$R" "$N" "$*"; missing=1; }
hint() { printf '        %s%s%s\n' "$D" "$*" "$N"; }
have() { command -v "$1" >/dev/null 2>&1; }

# "1.88" <= "1.90.1" ?
version_ge() { [[ "$(printf '%s\n%s\n' "$2" "$1" | sort -V | head -1)" == "$2" ]]; }

OS="$(uname -s)"
DISTRO=""
if [[ "$OS" == Linux && -r /etc/os-release ]]; then
    # shellcheck disable=SC1091
    DISTRO="$(. /etc/os-release; echo "${ID:-} ${ID_LIKE:-}")"
fi

# package-manager specific install hint for a logical dependency
pkg_hint() {
    local what="$1"
    if [[ "$OS" == Darwin ]]; then
        case "$what" in
            mpv) hint "brew install mpv" ;;
            ffmpeg) hint "brew install ffmpeg" ;;
            icons) hint "brew install librsvg imagemagick" ;;
            cc) hint "xcode-select --install" ;;
        esac
        return
    fi
    case "$DISTRO" in
        *arch*)
            case "$what" in
                mpv) hint "sudo pacman -S mpv" ;;
                ffmpeg) hint "sudo pacman -S ffmpeg" ;;
                icons) hint "sudo pacman -S librsvg imagemagick" ;;
                clipboard) hint "sudo pacman -S wl-clipboard   (or xclip on X11)" ;;
                cc) hint "sudo pacman -S base-devel" ;;
            esac ;;
        *debian*|*ubuntu*)
            case "$what" in
                mpv) hint "sudo apt install libmpv-dev pkg-config" ;;
                ffmpeg) hint "sudo apt install ffmpeg" ;;
                icons) hint "sudo apt install librsvg2-bin imagemagick" ;;
                clipboard) hint "sudo apt install wl-clipboard   (or xclip on X11)" ;;
                cc) hint "sudo apt install build-essential" ;;
            esac ;;
        *fedora*|*rhel*)
            case "$what" in
                mpv) hint "sudo dnf install mpv-libs-devel   (RPM Fusion)" ;;
                ffmpeg) hint "sudo dnf install ffmpeg   (RPM Fusion)" ;;
                icons) hint "sudo dnf install librsvg2-tools ImageMagick" ;;
                clipboard) hint "sudo dnf install wl-clipboard   (or xclip on X11)" ;;
                cc) hint "sudo dnf groupinstall 'Development Tools'" ;;
            esac ;;
        *suse*)
            case "$what" in
                mpv) hint "sudo zypper install mpv-devel" ;;
                ffmpeg) hint "sudo zypper install ffmpeg" ;;
                icons) hint "sudo zypper install rsvg-convert ImageMagick" ;;
                clipboard) hint "sudo zypper install wl-clipboard" ;;
                cc) hint "sudo zypper install -t pattern devel_basis" ;;
            esac ;;
        *)
            case "$what" in
                mpv) hint "install your distro's libmpv development package" ;;
                ffmpeg) hint "install ffmpeg (provides ffmpeg + ffprobe)" ;;
            esac ;;
    esac
}

echo "vidtrimmer dependency check ($OS${DISTRO:+, ${DISTRO%% *}})"
echo
echo "build:"

if have cargo && have rustc; then
    rv="$(rustc --version | awk '{print $2}')"
    if version_ge "$rv" "$MIN_RUST"; then
        ok "rust $rv"
    else
        fail "rust $rv is too old (need >= $MIN_RUST)"
        hint "rustup update   (or update your distro's rust package)"
    fi
else
    fail "rust toolchain (cargo + rustc) not found"
    hint "https://rustup.rs   or your package manager"
fi

if have cc || have gcc || have clang; then
    ok "C linker"
else
    fail "no C compiler/linker (cc, gcc or clang)"
    pkg_hint cc
fi

libmpv_found=""
if [[ "$OS" == Darwin ]]; then
    if have brew; then
        prefix="$(brew --prefix)"
        if [[ -e "$prefix/lib/libmpv.dylib" ]]; then
            libmpv_found="$prefix/lib/libmpv.dylib"
        fi
    else
        warn "Homebrew not found; looking for libmpv in /usr/local and /opt/homebrew only"
        hint "https://brew.sh"
    fi
    for d in /opt/homebrew/lib /usr/local/lib /opt/local/lib; do
        [[ -z "$libmpv_found" && -e "$d/libmpv.dylib" ]] && libmpv_found="$d/libmpv.dylib"
    done
else
    if have pkg-config && pkg-config --exists mpv; then
        libmpv_found="libmpv $(pkg-config --modversion mpv) (pkg-config)"
    elif have ldconfig && ldconfig -p 2>/dev/null | grep -q 'libmpv\.so '; then
        libmpv_found="libmpv.so (ldconfig)"
    elif have ldconfig && ldconfig -p 2>/dev/null | grep -q 'libmpv\.so\.'; then
        fail "libmpv runtime found but not the development symlink (libmpv.so)"
        pkg_hint mpv
        libmpv_found="-"
    fi
fi
if [[ -n "$libmpv_found" && "$libmpv_found" != "-" ]]; then
    ok "$libmpv_found"
elif [[ -z "$libmpv_found" ]]; then
    fail "libmpv not found"
    pkg_hint mpv
fi

echo
echo "runtime:"
for tool in ffmpeg ffprobe; do
    if have "$tool"; then
        ok "$tool ($("$tool" -version 2>/dev/null | head -1 | awk '{print $3}'))"
    else
        fail "$tool not found on PATH"
        pkg_hint ffmpeg
    fi
done

echo
echo "optional:"
if have rsvg-convert && have magick; then
    ok "rsvg-convert + magick (icon rendering)"
else
    warn "rsvg-convert/magick missing: the committed icon files are used as-is"
    pkg_hint icons
fi
if [[ "$OS" == Linux ]]; then
    if have wl-copy || have xclip; then
        ok "clipboard tool ($(have wl-copy && echo wl-copy || echo xclip))"
    else
        warn "no wl-copy/xclip: 'copy file to clipboard after export' won't work"
        pkg_hint clipboard
    fi
fi

echo
if [[ $missing -eq 0 ]]; then
    echo "${G}all required dependencies found${N}"
else
    echo "${R}missing required dependencies (see above)${N}"
fi
exit $missing
