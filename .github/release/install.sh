#!/bin/sh
# VibeLang installer: downloads the `vibe` binary for this machine from the
# GitHub release and puts it into ~/.local/bin.
#
#   curl -fsSL https://vibelang.org/install.sh | sh
#
# Nothing is installed system-wide and nothing needs root.
#
# Settings (environment variables):
#   VIBE_VERSION      version to install, e.g. 0.5.0 (default: latest release)
#   VIBE_INSTALL_DIR  where the binary goes (default: ~/.local/bin)
#   VIBE_FLAVOR       portable | pipewire (default: chosen for this system)
#   VIBE_BASE_URL     download location (default: the GitHub releases)

set -eu

REPO="trusch/vibelang"
# The portable build runs on glibc of at least this version; the pipewire
# build additionally needs the glibc and PipeWire of Ubuntu 24.04.
PORTABLE_GLIBC="2.28"
PIPEWIRE_GLIBC="2.39"

say() { printf '%s\n' "$*"; }
fail() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }
have() { command -v "$1" >/dev/null 2>&1; }

# version_at_least A B: true when dotted version A >= B.
version_at_least() {
    [ "$(printf '%s\n%s\n' "$2" "$1" | sort -t. -k1,1n -k2,2n | head -n 1)" = "$2" ]
}

detect_arch() {
    case "$(uname -m)" in
        x86_64 | amd64) echo x86_64 ;;
        aarch64 | arm64) echo aarch64 ;;
        *) fail "no prebuilt binary for $(uname -m). Build from source: https://github.com/$REPO#install" ;;
    esac
}

# Prints the glibc version, or nothing when the system does not use glibc.
detect_glibc() {
    if have getconf && getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
        getconf GNU_LIBC_VERSION | awk '{print $2}'
    elif have ldd; then
        ldd --version 2>&1 | awk 'NR == 1 && /GLIBC|GNU libc/ {print $NF}'
    fi
}

has_pipewire_library() {
    if have ldconfig && ldconfig -p 2>/dev/null | grep -q 'libpipewire-0\.3\.so\.0'; then
        return 0
    fi
    for dir in /usr/lib /usr/lib64 /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /lib64; do
        [ -e "$dir/libpipewire-0.3.so.0" ] && return 0
    done
    return 1
}

latest_version() {
    url=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest") \
        || fail "could not reach GitHub to find the latest release"
    case "$url" in
        */tag/v*) echo "${url##*/tag/v}" ;;
        *) fail "no published release found at https://github.com/$REPO/releases" ;;
    esac
}

sha256_of() {
    if have sha256sum; then
        sha256sum "$1" | awk '{print $1}'
    elif have shasum; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        fail "need sha256sum or shasum to check the download"
    fi
}

dependency_hints() {
    missing_synth=""
    missing_jack=""
    have scsynth || missing_synth=1
    have pw-jack || have jackd || have jackdbus || missing_jack=1
    [ -z "$missing_synth$missing_jack" ] && return 0

    say ""
    say "vibe makes sound through SuperCollider and PipeWire (or JACK). Still missing here:"
    [ -n "$missing_synth" ] && say "  - SuperCollider's audio server (scsynth)"
    [ -n "$missing_jack" ] && say "  - PipeWire's JACK support (pw-jack) or a JACK server"
    if have apt-get; then
        say "Install with:  sudo apt install supercollider-server pipewire-jack"
    elif have dnf; then
        say "Install with:  sudo dnf install supercollider pipewire-jack-audio-connection-kit"
    elif have pacman; then
        say "Install with:  sudo pacman -S supercollider pipewire-jack"
    elif have zypper; then
        say "Install with:  sudo zypper install supercollider pipewire-jack"
    else
        say "Install them with your distribution's package manager."
    fi
}

main() {
    have curl || fail "curl is required"
    have tar || fail "tar is required"

    case "$(uname -s)" in
        Linux) ;;
        Darwin) fail "there is no macOS binary yet. Build from source: https://github.com/$REPO#install" ;;
        MINGW* | MSYS* | CYGWIN*) fail "on Windows, download the .zip from https://github.com/$REPO/releases" ;;
        *) fail "unsupported system $(uname -s)" ;;
    esac

    arch=$(detect_arch)
    glibc=$(detect_glibc)
    [ -n "$glibc" ] || fail "this system does not use glibc (musl, for example Alpine, is not supported). Build from source: https://github.com/$REPO#install"
    version_at_least "$glibc" "$PORTABLE_GLIBC" \
        || fail "glibc $glibc is too old; the binaries need $PORTABLE_GLIBC or newer. Build from source: https://github.com/$REPO#install"

    flavor="${VIBE_FLAVOR:-}"
    if [ -z "$flavor" ]; then
        if version_at_least "$glibc" "$PIPEWIRE_GLIBC" && has_pipewire_library; then
            flavor=pipewire
        else
            flavor=portable
        fi
    fi
    case "$flavor" in
        portable) suffix="" ;;
        pipewire) suffix="-pipewire" ;;
        *) fail "VIBE_FLAVOR must be portable or pipewire, not '$flavor'" ;;
    esac

    version="${VIBE_VERSION:-}"
    [ -n "$version" ] || version=$(latest_version)
    version="${version#v}"

    name="vibe-$version-$arch-linux$suffix"
    base="${VIBE_BASE_URL:-https://github.com/$REPO/releases/download}"
    url="$base/v$version/$name.tar.gz"
    install_dir="${VIBE_INSTALL_DIR:-$HOME/.local/bin}"

    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT INT TERM

    say "Installing vibe $version ($arch, $flavor build, glibc $glibc)"
    say "  from $url"
    curl -fsSL "$url" -o "$work/$name.tar.gz" || fail "download failed: $url"
    curl -fsSL "$url.sha256" -o "$work/$name.tar.gz.sha256" || fail "download failed: $url.sha256"

    expected=$(awk '{print $1}' "$work/$name.tar.gz.sha256")
    actual=$(sha256_of "$work/$name.tar.gz")
    [ "$expected" = "$actual" ] || fail "checksum mismatch for $name.tar.gz (expected $expected, got $actual)"

    tar -xzf "$work/$name.tar.gz" -C "$work"
    [ -f "$work/$name/vibe" ] || fail "the archive does not contain $name/vibe"

    mkdir -p "$install_dir"
    # Replace through a rename so a running vibe keeps its old file.
    cp "$work/$name/vibe" "$install_dir/.vibe.new"
    chmod 755 "$install_dir/.vibe.new"
    mv -f "$install_dir/.vibe.new" "$install_dir/vibe"

    reported=$("$install_dir/vibe" --version 2>&1) || fail "the installed binary does not start: $reported"
    say "  installed $reported to $install_dir/vibe"

    case ":$PATH:" in
        *":$install_dir:"*) ;;
        *)
            say ""
            say "$install_dir is not on your PATH. Add this line to your shell profile:"
            say "  export PATH=\"$install_dir:\$PATH\""
            ;;
    esac

    dependency_hints

    say ""
    say "Try it:  vibe --help      Docs and a guided tour: https://vibelang.org"
}

# Run only when the whole script has arrived (protects against a cut-off download).
main "$@"
