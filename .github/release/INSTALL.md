# Installing VibeLang

## Linux: one line

```sh
curl -fsSL https://vibelang.org/install.sh | sh
```

The script downloads the `vibe` binary that fits your machine, checks its
checksum and puts it into `~/.local/bin`. It needs no root and changes nothing
else. To read it first: <https://vibelang.org/install.sh>.

Options: `VIBE_VERSION=0.5.0` for a specific version, `VIBE_INSTALL_DIR=/some/dir`
for another place, `VIBE_FLAVOR=portable` or `pipewire` to choose the build
yourself:

```sh
curl -fsSL https://vibelang.org/install.sh | VIBE_INSTALL_DIR=/usr/local/bin sh
```

## Downloads

| Archive | For | Needs |
|---|---|---|
| `vibe-<version>-x86_64-linux.tar.gz` | 64-bit Intel/AMD Linux, portable build | glibc 2.28 or newer (Debian 10, Ubuntu 20.04, RHEL 8 and anything later) |
| `vibe-<version>-aarch64-linux.tar.gz` | 64-bit ARM Linux (Raspberry Pi 4/5 and similar), portable build | as above |
| `vibe-<version>-x86_64-linux-pipewire.tar.gz` | as the first, plus PipeWire-native MIDI 2.0 input | glibc 2.39 and PipeWire 1.0 or newer (Ubuntu 24.04, Debian 13, Fedora 40, current Arch) |
| `vibe-<version>-aarch64-linux-pipewire.tar.gz` | as the second, plus PipeWire-native MIDI 2.0 input | as above |
| `vibe-<version>-x86_64-windows.zip` | 64-bit Windows, **preview** | see below |

The portable build has every feature except PipeWire-native MIDI 2.0 input;
MIDI through ALSA, which PipeWire also provides, works in both. The install
script takes the pipewire build when the system is new enough and the portable
build otherwise.

By hand:

```sh
sha256sum -c vibe-0.5.0-x86_64-linux.tar.gz.sha256
tar -xzf vibe-0.5.0-x86_64-linux.tar.gz
install -m 755 vibe-0.5.0-x86_64-linux/vibe ~/.local/bin/vibe
vibe --version
```

## What you need on the machine

- **SuperCollider** (`scsynth`), which makes the sound.
- **PipeWire** with its JACK support, or **JACK**.
- The ALSA library (`libasound2`), which a desktop Linux already has.
- For samples from web addresses: `curl`, and `unzip` and `ffmpeg` for archives and other formats.

| Distribution | Command |
|---|---|
| Debian, Ubuntu | `sudo apt install supercollider-server pipewire-jack` |
| Fedora | `sudo dnf install supercollider pipewire-jack-audio-connection-kit` |
| Arch | `sudo pacman -S supercollider pipewire-jack` |

The standard library of sounds is inside the binary and is unpacked on first start.

## Windows (preview)

The Windows binary is built and starts, but sound output on Windows has not
been tested for this release. It needs SuperCollider for Windows with `scsynth`
on the `PATH`. Unpack the zip and run `vibe.exe` from a terminal. Reports are
welcome at <https://github.com/trusch/vibelang/issues>.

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

VibeLang's own code is licensed under MIT OR Apache-2.0. These binaries include
Ableton Link, so the binaries are distributed under the GPL (version 2 or
later, `LICENSE-GPL` in the archive); the source is this repository at the tag of the release. To get a
binary without Link under MIT/Apache terms, build from source as described in
the License section of `README.md`.
