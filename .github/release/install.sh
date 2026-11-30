#!/bin/sh
# VibeLang installer: downloads the `vibe` binary for this machine from the
# GitHub release and puts it into ~/.local/bin.
#
#   curl -fsSL https://github.com/trusch/vibelang/releases/download/v0.5.0/install.sh | VIBE_VERSION=0.5.0 sh
#
# The binary needs no root. If SuperCollider or a JACK-compatible sound server
# is missing, the script offers to install them with your package manager,
# which asks for your password through sudo.
#
# Settings (environment variables):
#   VIBE_VERSION      version to install, e.g. 0.5.0 (default: latest release)
#   VIBE_INSTALL_DIR  where the binary goes (default: ~/.local/bin)
#   VIBE_FLAVOR       portable | pipewire (default: chosen for this system)
#   VIBE_INSTALL_DEPS ask | yes | no: install missing system packages
#                     (SuperCollider, PipeWire's JACK support, ALSA) with the
#                     distribution's package manager. Default: ask.
#   VIBE_BASE_URL     download location (default: the GitHub releases)

set -eu

REPO="trusch/vibelang"
# The portable build runs on glibc of at least this version; the pipewire
# build additionally needs the glibc and PipeWire of Ubuntu 24.04.
PORTABLE_GLIBC="2.28"
PIPEWIRE_GLIBC="2.39"
PIPEWIRE_MIN="1.0"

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
        version=$(getconf GNU_LIBC_VERSION)
        echo "${version##* }"
    elif have ldd; then
        ldd --version 2>&1 | sed -n '1{/GLIBC\|GNU libc/s/.* //p;}'
    fi
}

has_supported_pipewire() {
    has_library libpipewire-0.3.so.0 || return 1
    for tool in pw-cli pipewire; do
        have "$tool" || continue
        output=$("$tool" --version 2>/dev/null) || continue
        linked=$(printf '%s\n' "$output" | sed -n 's/^Linked with libpipewire \([0-9][0-9]*\.[0-9][0-9]*\).*/\1/p')
        [ -n "$linked" ] && version_at_least "$linked" "$PIPEWIRE_MIN" && return 0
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
        digest=$(sha256sum < "$1") || return 1
    elif have shasum; then
        digest=$(shasum -a 256 < "$1") || return 1
    else
        fail "need sha256sum or shasum to check the download"
    fi
    printf '%s\n' "${digest%% *}"
}

has_library() {
    if have ldconfig && ldconfig -p 2>/dev/null | grep -Fq "$1"; then
        return 0
    fi
    for dir in /usr/lib /usr/lib64 /lib64 /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu; do
        [ -e "$dir/$1" ] && return 0
    done
    return 1
}

# Sets MISSING to the words scsynth, jack, alsa for what this machine lacks.
find_missing() {
    MISSING=""
    have scsynth || MISSING="$MISSING scsynth"
    have pw-jack || have jackd || have jackdbus || MISSING="$MISSING jack"
    has_library 'libasound.so.2' || MISSING="$MISSING alsa"
}

describe_missing() {
    for item in $MISSING; do
        case "$item" in
            scsynth) say "  - SuperCollider's audio server (scsynth), which makes the sound" ;;
            jack) say "  - PipeWire's JACK support (pw-jack) or a JACK server" ;;
            alsa) say "  - the ALSA library (libasound), which vibe needs to start" ;;
        esac
    done
}

# Sets PM to the package manager and PACKAGES to its names for MISSING.
# PM stays empty when the distribution is not one we know packages for.
plan_packages() {
    PM=""
    PACKAGES=""
    if have apt-get; then
        PM=apt-get
        for item in $MISSING; do
            case "$item" in
                scsynth) PACKAGES="$PACKAGES supercollider-server" ;;
                jack) PACKAGES="$PACKAGES pipewire-jack" ;;
                alsa)
                    # Ubuntu 24.04 and Debian 13 renamed the package.
                    if apt-cache show libasound2t64 >/dev/null 2>&1; then
                        PACKAGES="$PACKAGES libasound2t64"
                    else
                        PACKAGES="$PACKAGES libasound2"
                    fi
                    ;;
            esac
        done
    elif have dnf; then
        PM=dnf
        for item in $MISSING; do
            case "$item" in
                scsynth) PACKAGES="$PACKAGES supercollider" ;;
                jack) PACKAGES="$PACKAGES pipewire-jack-audio-connection-kit" ;;
                alsa) PACKAGES="$PACKAGES alsa-lib" ;;
            esac
        done
    elif have pacman; then
        PM=pacman
        for item in $MISSING; do
            case "$item" in
                scsynth) PACKAGES="$PACKAGES supercollider" ;;
                jack) PACKAGES="$PACKAGES pipewire-jack" ;;
                alsa) PACKAGES="$PACKAGES alsa-lib" ;;
            esac
        done
    elif have zypper; then
        PM=zypper
        for item in $MISSING; do
            case "$item" in
                scsynth) PACKAGES="$PACKAGES supercollider" ;;
                jack) PACKAGES="$PACKAGES pipewire-jack" ;;
                alsa) PACKAGES="$PACKAGES libasound2" ;;
            esac
        done
    fi
    PACKAGES="${PACKAGES# }"
}

# The command line that installs PACKAGES, for display and for running.
package_command() {
    case "$PM" in
        apt-get) echo "apt-get install -y $PACKAGES" ;;
        dnf) echo "dnf install -y $PACKAGES" ;;
        pacman) echo "pacman -S --needed --noconfirm $PACKAGES" ;;
        zypper) echo "zypper --non-interactive install $PACKAGES" ;;
    esac
}

# True when a terminal can be opened. The script itself usually arrives on
# stdin (curl | sh), so questions and package managers must not read stdin:
# they would swallow the rest of the script.
have_terminal() {
    # In a subshell: a failed redirection on a builtin would end the script.
    (exec < /dev/tty) 2>/dev/null
}

# Runs a command with the terminal as its input, or no input at all.
with_terminal() {
    if have_terminal; then
        "$@" < /dev/tty
    else
        "$@" < /dev/null
    fi
}

# Asks on the terminal even when the script itself arrives on stdin.
confirm() {
    have_terminal || return 1
    printf '%s [Y/n] ' "$1" > /dev/tty
    read -r answer < /dev/tty || return 1
    case "$answer" in
        "" | y | Y | yes | Yes) return 0 ;;
        *) return 1 ;;
    esac
}

install_dependencies() {
    find_missing
    [ -n "$MISSING" ] || return 0

    say ""
    say "Missing on this machine:"
    describe_missing

    plan_packages
    if [ -z "$PM" ]; then
        say "Install them with your distribution's package manager (SuperCollider, PipeWire with JACK support, ALSA)."
        return 0
    fi

    if [ "$(id -u)" = 0 ]; then
        as_root=""
    elif have sudo; then
        as_root="sudo "
    else
        say "Install them as root with:  $(package_command)"
        return 0
    fi
    command="$as_root$(package_command)"

    case "$deps_mode" in
        yes) ;;
        no)
            say "Install them with:  $command"
            return 0
            ;;
        ask)
            if ! have_terminal; then
                say "No terminal to ask on. Install them with:  $command"
                say "or run the installer again with VIBE_INSTALL_DEPS=yes."
                return 0
            fi
            if ! confirm "Install them now with '$command'?"; then
                say "Skipped. Install them later with:  $command"
                return 0
            fi
            ;;
    esac

    say "Running: $command"
    # The package lists of a fresh Debian or Ubuntu system may be empty.
    # shellcheck disable=SC2086  # $as_root and $command are word lists on purpose
    if [ "$PM" = apt-get ]; then
        with_terminal ${as_root}apt-get update || say "apt-get update failed; trying the install anyway"
    fi
    # shellcheck disable=SC2086
    if ! with_terminal $command; then
        say ""
        say "The package manager reported an error."
        say "Check the message above and run again:  $command"
        if [ "$PM" = pacman ]; then
            say "If packages were not found, update the system first:  ${as_root}pacman -Syu"
        fi
        return 0
    fi

    find_missing
    if [ -n "$MISSING" ]; then
        say ""
        say "Still missing after the package installation:"
        describe_missing
    fi
}

# Debian and Ubuntu keep PipeWire's JACK library out of the default library
# path, so programs reach it through the pw-jack wrapper.
sound_server_hint() {
    if have apt-get && have pw-jack && ! ls /etc/ld.so.conf.d/pipewire-jack*.conf >/dev/null 2>&1; then
        say ""
        say "If your desktop uses PipeWire (the default on current Debian and Ubuntu),"
        say "start vibe through its JACK wrapper:  pw-jack vibe beat.vibe"
    fi
}

cleanup() {
    rm -rf -- "$work"
    if [ -n "$stage" ]; then
        rm -rf -- "$stage"
    fi
}

report_path() {
    resolved=$(command -v vibe || :)
    if [ -z "$resolved" ]; then
        say "$install_dir is not on your PATH."
    elif [ "$(readlink -f -- "$resolved")" = "$install_dir/vibe" ]; then
        return
    else
        say "PATH resolves vibe to $resolved, which shadows $install_dir/vibe."
    fi
    say "Use $install_dir/vibe, or prepend the directory in your shell:"
    say "  export PATH=\"$install_dir:\$PATH\""
    say "If your shell cached a previous location, run: hash -r"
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
        if version_at_least "$glibc" "$PIPEWIRE_GLIBC" && has_supported_pipewire; then
            flavor=pipewire
        else
            flavor=portable
        fi
    elif [ "$flavor" = pipewire ]; then
        version_at_least "$glibc" "$PIPEWIRE_GLIBC" \
            || fail "the PipeWire build requires glibc $PIPEWIRE_GLIBC or newer; use VIBE_FLAVOR=portable"
        has_supported_pipewire \
            || fail "the PipeWire build requires libpipewire $PIPEWIRE_MIN or newer, verified by pw-cli or pipewire --version; use VIBE_FLAVOR=portable"
    elif [ "$flavor" != portable ]; then
        fail "VIBE_FLAVOR must be portable or pipewire, not '$flavor'"
    fi
    suffix=""
    [ "$flavor" = portable ] || suffix="-pipewire"

    deps_mode="${VIBE_INSTALL_DEPS:-ask}"
    case "$deps_mode" in
        ask | yes | no) ;;
        *) fail "VIBE_INSTALL_DEPS must be ask, yes or no, not '$deps_mode'" ;;
    esac

    version="${VIBE_VERSION:-}"
    [ -n "$version" ] || version=$(latest_version)
    version="${version#v}"
    case "$version" in
        "" | [!0-9]* | *[!0-9A-Za-z.+-]*) fail "invalid release version '$version'" ;;
    esac

    name="vibe-$version-$arch-linux$suffix"
    base="${VIBE_BASE_URL:-https://github.com/$REPO/releases/download}"
    url="$base/v$version/$name.tar.gz"
    install_dir="${VIBE_INSTALL_DIR:-$HOME/.local/bin}"

    work=$(mktemp -d)
    stage=""
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM

    say "Installing vibe $version ($arch, $flavor build, glibc $glibc)"
    say "  from $url"
    curl -fsSL -o "$work/$name.tar.gz" -- "$url" || fail "download failed: $url"
    curl -fsSL -o "$work/$name.tar.gz.sha256" -- "$url.sha256" || fail "download failed: $url.sha256"

    expected=$(cut -d' ' -f1 "$work/$name.tar.gz.sha256")
    case "$expected" in
        "" | *[!0-9a-f]*) fail "invalid checksum for $name.tar.gz" ;;
    esac
    [ "${#expected}" -eq 64 ] || fail "invalid checksum for $name.tar.gz"
    actual=$(sha256_of "$work/$name.tar.gz") || fail "could not compute the download checksum"
    [ "$expected" = "$actual" ] || fail "checksum mismatch for $name.tar.gz (expected $expected, got $actual)"

    mkdir -p -- "$install_dir"
    install_dir=$(CDPATH='' cd -- "$install_dir" && pwd -P)
    stage=$(mktemp -d "$install_dir/.vibe-install.XXXXXX")
    # Read only the executable member instead of unpacking archive paths.
    tar -xOzf "$work/$name.tar.gz" -- "$name/vibe" > "$stage/vibe" \
        || fail "could not extract $name/vibe from the archive"
    [ -s "$stage/vibe" ] || fail "the archive contains an empty $name/vibe"
    chmod 755 "$stage/vibe"

    # ALSA may need to be installed before the staged executable can start.
    install_dependencies

    if have timeout; then
        reported=$(timeout -k 2s 15s "$stage/vibe" --version 2>&1) \
            || fail "staged vibe failed to start: $reported"
    else
        reported=$("$stage/vibe" --version 2>&1) || fail "staged vibe failed to start: $reported"
    fi
    [ "$reported" = "vibe $version" ] \
        || fail "expected 'vibe $version' but the staged binary reported '$reported'"

    # Stage on the destination filesystem so replacement is a single rename.
    mv -fT -- "$stage/vibe" "$install_dir/vibe"
    say "$reported installed to $install_dir/vibe"
    report_path
    sound_server_hint

    say ""
    say "Try it:  \"$install_dir/vibe\" --help      Docs and a guided tour: https://vibelang.org"
}

# Run only when the whole script has arrived (protects against a cut-off download).
main "$@"
