---
title: CLI Commands
id: cli-commands
status: open
tags:
- reference
labels:
  area: workflow
  topic: cli
created: 2026-03-11T08:36:07.857370914+01:00
updated: 2026-03-11T08:36:07.857370914+01:00
---

# CLI Commands

## Installation

```bash
cargo install vibelang-cli
```

## Commands

```bash
vibe my_song.vibe                  # play with hot reload
vibe run --no-watch my_song.vibe   # opt out of default watch
vibe run -I ../lib my_song.vibe        # additional import search path
vibe --help                        # show help
```

The executable is `vibe`; `vibelang`, `-w` and runtime `--ext-*` flags are not
current commands. Default-feature local scripts enable fs/exec/net; disable
with `--no-extensions`, or `--no-fs`, `--no-exec`, `--no-net` individually.
HTTP `/eval` disables them unless `--api-allow-extensions` is supplied.
Registry install selects published artifacts, not the unpublished native
0.5.0 candidate. See [migrations](../../../../RELEASE_NOTES.md#migrating-from-v040).

## Prerequisites

- SuperCollider installed and running
- JACK Audio active (Linux/Mac)
- Rust toolchain (for cargo install)
