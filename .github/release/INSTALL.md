# Installing VibeLang

## Linux: one line

Once v0.5.1 is published, use the `install.sh` attached to its GitHub release.

```sh
curl -fsSL https://github.com/trusch/vibelang/releases/download/v0.5.1/install.sh | VIBE_VERSION=0.5.1 sh
```

The script checks the download checksum and runs the staged binary to verify
startup and the requested version. It then replaces `vibe` in one rename.
A failed check leaves an existing `vibe` intact. If another `vibe` is first
on your PATH, the script reports the path. Use the installed executable directly
or put its directory first on your PATH and run `hash -r` in your shell.

The default install directory needs no root privileges. The script can use
your package manager to install missing SuperCollider, JACK support and ALSA
packages as root.

| Environment variable | Values |
|---|---|
| `VIBE_VERSION` | Release version, for example `0.5.1`. If omitted, the script looks up the latest published GitHub release. |
| `VIBE_INSTALL_DIR` | Destination directory, default `$HOME/.local/bin`. |
| `VIBE_FLAVOR` | `portable` or `pipewire`. If omitted, the script picks the build. |
| `VIBE_INSTALL_DEPS` | `ask` prompts via the terminal when packages are missing and skips package changes without a terminal. `yes` requests package installation. `no` skips package changes. The default is `ask`. |

Use `VIBE_INSTALL_DEPS=no` to install only the binary without prompting. The
staged binary still needs its runtime libraries to pass the startup check.

## Downloads

| Archive | For | Needs |
|---|---|---|
| `vibe-<version>-x86_64-linux.tar.gz` | 64-bit Intel/AMD Linux, portable build | glibc 2.28 or newer (Debian 10, Ubuntu 20.04, RHEL 8 and anything later) |
| `vibe-<version>-aarch64-linux.tar.gz` | 64-bit ARM Linux (Raspberry Pi 4/5 and similar), portable build | as above |
| `vibe-<version>-x86_64-linux-pipewire.tar.gz` | as the first, plus PipeWire-native MIDI 2.0 input | glibc 2.39 and PipeWire 1.0 or newer (Ubuntu 24.04, Debian 13, Fedora 40, current Arch) |
| `vibe-<version>-aarch64-linux-pipewire.tar.gz` | as the second, plus PipeWire-native MIDI 2.0 input | as above |
| `vibe-<version>-x86_64-windows.zip` | 64-bit Windows, **preview** | see below |

Both Linux builds have ALSA MIDI. The PipeWire build adds PipeWire-native MIDI
2.0 input. When selecting the PipeWire build, the installer checks glibc 2.39 or
newer and looks for the shared library and a linked version of 1.0 or newer in
`pw-cli --version` or `pipewire --version`. Automatic selection falls back to
the portable build when these checks cannot confirm compatibility.

By hand:

```sh
sha256sum -c vibe-0.5.1-x86_64-linux.tar.gz.sha256 &&
    tar -xzf vibe-0.5.1-x86_64-linux.tar.gz &&
    reported=$(./vibe-0.5.1-x86_64-linux/vibe --version) &&
    test "$reported" = "vibe 0.5.1" &&
    mkdir -p "$HOME/.local/bin" &&
    install -m 755 vibe-0.5.1-x86_64-linux/vibe "$HOME/.local/bin/vibe"
```

## What you need on the machine

- **SuperCollider** (`scsynth`), which makes the sound.
- **PipeWire** with its JACK support, or **JACK**.
- The ALSA runtime library (`libasound.so.2`) and the C++ runtime (`libstdc++.so.6`).
- For samples from web addresses: `curl`, and `unzip` and `ffmpeg` for archives and other formats.

| Distribution | Command |
|---|---|
| Debian, Ubuntu | `sudo apt install supercollider-server pipewire-jack` |
| Fedora | `sudo dnf install supercollider pipewire-jack-audio-connection-kit` |
| Arch | `sudo pacman -S supercollider pipewire-jack` |

The embedded standard library is unpacked when VibeLang first needs it. On Linux,
it uses `${XDG_DATA_HOME:-$HOME/.local/share}/vibelang/stdlib`. Before upgrading,
save edits to bundled files. See the [release notes](https://github.com/trusch/vibelang/blob/v0.5.1/RELEASE_NOTES.md)
for cache upgrade and rollback details.

## Windows (preview)

The x86_64 Windows preview covers CLI startup. Audio on Windows remains
unqualified. Install SuperCollider for Windows, unpack the zip, and start
`scsynth.exe` manually. In PowerShell, substitute your actual SuperCollider
path and leave this terminal open.

```powershell
& 'C:\Program Files\SuperCollider-<version>\scsynth.exe' -u 57110
```

In another terminal, run from the unpacked archive directory with your script.

```powershell
.\vibe.exe run --no-boot --scsynth-addr 127.0.0.1:57110 .\beat.vibe
```

Report preview issues on [GitHub](https://github.com/trusch/vibelang/issues).

## First run

```sh
cat > beat.vibe <<'EOF'
import "stdlib/drums/kicks/kick_808.vibe";
set_tempo(120);
let kick = voice("kick").synth("kick_808").gain(db(-6));
pattern("four").on(kick).step("x... x... x... x...").start();
EOF
vibe beat.vibe
```

A guided tour runs in the browser at <https://vibelang.org/#/playground/tour/>.

## Licence

VibeLang's own code is licensed under MIT OR Apache-2.0. These binaries use
the MIT option for VibeLang and include Ableton Link under GPL version 2 or
later (`LICENSE-GPL` in the archive). The source and Link-free build
instructions are in the [v0.5.1 README](https://github.com/trusch/vibelang/blob/v0.5.1/README.md#-license).
The [rusty_link 0.4.9 source archive](https://static.crates.io/crates/rusty_link/rusty_link-0.4.9.crate)
includes the Link SDK pinned by `Cargo.lock`.
