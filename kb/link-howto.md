# Ableton Link how-to

[Ableton Link](https://github.com/Ableton/link) is Ableton's open tempo-sync
protocol. Peers on one LAN discover each other over UDP multicast and share a
single session timeline: **tempo**, **beat phase** (where in the bar everyone
is) and, with start/stop sync, the **play state**. Bitwig Studio, Ableton
Live, Reaper, many iOS/Android apps and hardware such as the Elektron boxes
speak it. vibelang joins such a session as a regular peer: the Link session
becomes the transport's time source, and vibelang's own `set_tempo`, start
and stop are pushed back into the session.

Support lives behind the Cargo feature `link` (on by default in
`vibelang-cli`, native targets only; the wasm build has no Link). It is
implemented as an alternate time source for the transport, not as a
drift-correction loop: every runtime tick captures the Link session state
and derives tempo, current beat and play state from it.

Current candidate verification is pending. Link-free profiles hide `--link`
and reject script/HTTP enabling with an unsupported-feature error; they do not
silently accept it with a warning. An explicitly configured disabled quantum is
remembered when enabling later without a new quantum. Historical peer results
below are not current-candidate audio/device qualification.

## Enabling

Three surfaces feed the same runtime message; use whichever fits.

| Surface | Enable | Quantum |
|---|---|---|
| Script | `link(true);` (`link(false)` leaves the session) | `link_quantum(4);` (int or float) |
| CLI | `vibe run --link track.vibe` | `--link-quantum <BEATS>` |
| HTTP | `PATCH /transport` with `{"link": true}` | `{"link_quantum": 4}` |

```rhai
link(true);
link_quantum(4);   // bar length in beats used for phase alignment (default 4)
set_tempo(120);    // pushed into the session; peers can change it too
```

```bash
vibe run --link --link-quantum 4 examples/link_demo.vibe -I .
```

```bash
curl -s -X PATCH localhost:1606/transport -H 'content-type: application/json' \
     -d '{"link": true, "link_quantum": 4}'
curl -s localhost:1606/transport
```

Rules that apply to all three:

- A script that never calls `link(...)` leaves the runtime's Link state
  alone. `--link` and HTTP changes therefore survive unrelated hot reloads,
  and a reload only sends a Link change when the script's explicit request
  differs from the runtime (`ReloadDiff.link_changed`).
- `link_quantum` on its own keeps the current enable flag. Non-finite or
  non-positive quanta are rejected (`--link-quantum` aborts startup, HTTP
  answers 400, the script call is ignored).
- The Link socket is only opened on the first enable. `link(false)` /
  `{"link": false}` disables discovery but keeps the instance for a later
  re-enable.
- Without the `link` feature the CLI flags are hidden, `link(true)` in a
  script logs `Reload: Ableton Link request ignored: ...` and the reload
  continues, and the HTTP PATCH fails with the error
  "Ableton Link support is not compiled in (enable the link feature)".

## Quantum and phase

The quantum is the bar length in beats that Link aligns phase to. vibelang
beat 0 sits on a quantum boundary of the session timeline, so
`current_beat mod quantum` equals the Link phase every other peer sees.
The default is 4 (`LinkStatus::quantum`), matching a 4/4 bar. This explicit
quarter-beat phase grid is independent of `set_time_signature`: for 3/4 or
6/8, choose `link_quantum(3)` when you want one local bar of phase alignment.
Changing the signature does not rewrite the Link quantum.

What that buys you is **bar alignment only**. Link does not carry
arrangement position, and Bitwig does not publish its 16-beat phrase
position, so a 4-bar sequence in vibelang and a 4-bar clip in Bitwig line up
on downbeats but not necessarily on phrase starts. Raising `link_quantum` to
8 or 16 only changes where vibelang's beat 0 lands on its own side; the
other app still aligns on its own quantum. If phrase alignment matters,
start both sides from stopped (see start/stop below) or nudge with a seek.

`seek` while Linked and playing re-anchors the session-to-vibelang beat
mapping, snapped to the nearest quantum boundary, so the landing position
may differ from the requested beat by up to half a quantum. Seeking while
stopped takes the position verbatim and re-anchors on the next start.

## Tempo ownership

Inside a session the **last writer wins**: a tempo change from Bitwig, from
a vibelang script, from `PATCH /transport {"bpm": ...}` or from any other
peer replaces the session tempo for everybody, and vibelang logs
`Link: tempo 120.00 -> 100.00 BPM` when it follows a peer.

The script's `set_tempo` is pushed into the session

- on the first load, and
- when the script's `set_tempo` value **changes** between reloads.

A reload with an unchanged `set_tempo` keeps whatever tempo the session
currently has, so a tempo dialled in on Bitwig survives editing patterns in
vibelang (commit 9a905ee: while Linked the diff compares script-vs-script
via `State::script_tempo` instead of script-vs-runtime). Without Link the
old behaviour stays: the script's `set_tempo` is re-applied on every reload.

MIDI clock out follows the Link tempo automatically because the transport
snapshot generation bumps on every tempo or play-state change.

## Start/stop sync

vibelang enables Link's start/stop sync on construction, so:

- vibelang `start` / `stop` (script, HTTP, MIDI) start and stop the session.
  On start, vibelang requests its beat 0 on the next quantum boundary.
- A peer pressing play starts vibelang's transport at beat 0 aligned to the
  quantum, logged as `Link: transport started (session beat N = beat 0)`.
- A peer pressing stop stops vibelang, logged `Link: transport stopped`;
  `current_beat` freezes at the beat Link recorded for the stop time (the
  session timeline itself keeps running while stopped).
- When Link is enabled while vibelang is already playing, the running state
  and tempo are pushed into the session on attach.

**Play state is not exchanged when peers first merge.** The Link SDK resets
the session's start/stop state when a peer joins a session
(`Controller.hpp`: `joinSession` calls `resetSessionStartStopState`, and a
peer's start/stop state is only applied when the session ids already
match). Only start/stop *transitions* after the merge propagate. So if
Bitwig connects while vibelang is already playing, or vibelang starts while
Bitwig is already running, both keep their own state until someone presses
play or stop once on either side. That single press brings them in sync.
This is SDK behaviour, not a vibelang bug, and Bitwig shows the same thing
against Live.

## Bitwig setup

1. Bitwig: Dashboard, **Settings**, **Synchronization**.
2. Turn on **Ableton Link**. The transport bar shows the Link button with the
   peer count.
3. Also enable the **Link start/stop** option in the same panel so play and
   stop follow the session. Without it Bitwig only shares tempo and phase.
4. Start vibelang with `--link` or `link(true)`. Within a couple of seconds
   Bitwig's Link counter shows one peer and `GET /transport` shows
   `"peers": 1`.
5. Press play or stop once on either side to align play state (see above).

Any other Link peer on the same network (Live, a phone app, Reaper) joins the
same session with no extra configuration.

## Observed behaviour

Live run of `examples/link_demo.vibe` against a second Link peer that
changed the tempo to 100 after 5 s, started at 8 s and stopped at 16 s,
while a `PATCH /transport {"bpm":133}` was sent from the vibelang side:

```
INFO vibe: Ableton Link requested via --link
INFO vibelang_core::handlers::transport: Ableton Link enabled: tempo 120.00 BPM, quantum 4, 0 peer(s)
INFO vibelang_core::handlers::groups: Finalized 1 groups with link synths
INFO vibe: Transport started
INFO vibelang_core::handlers::transport: Link: tempo 120.00 -> 100.00 BPM
INFO vibelang_core::handlers::transport: Link: transport stopped
```

`GET /transport` over the same run (other fields elided):

```json
{"bpm":120.0,"running":true,"current_beat":10.209,"link":{"enabled":true,"peers":1,"quantum":4.0}}
{"bpm":100.0,"running":true,"link":{"enabled":true,"peers":1,"quantum":4.0}}
{"bpm":133.0,"running":true,"link":{"enabled":true,"peers":1,"quantum":4.0}}
{"bpm":133.0,"running":false,"current_beat":35.8155,"link":{"enabled":true,"peers":1,"quantum":4.0}}
```

At the instant vibelang reported `current_beat` 10.209 the peer reported
phase 2.20: 10.209 mod 4 is 2.209, so bar phase was aligned. The same
`link` object is included in the `GET /live` snapshot.

## Troubleshooting

- **`peers` stays 0.** Both apps must be on the same network segment.
  Discovery is UDP multicast to `224.76.78.75:20808` (IPv6 `ff12::8080`,
  same port), so open UDP 20808 in the firewall on every machine and make
  sure multicast is not filtered. Typical blockers: VPN tunnels, Docker or
  libvirt bridge interfaces grabbing the default route, Wi-Fi access points
  with client isolation, and guest networks. On the same host Link works
  over loopback multicast.
- **Check the runtime view.** `curl -s localhost:1606/transport` returns
  `link.enabled`, `link.peers` and `link.quantum`. `enabled: false` means
  nobody turned Link on (or the binary was built without the feature).
- **Tempo does not follow the script.** That is intended while Linked: the
  script only pushes when its `set_tempo` value changes. Edit the value, or
  set it on the peer.
- **Play state disagrees after connecting.** See start/stop sync above:
  press play or stop once on either side.
- **Bar phase is off by a whole bar or two.** Both sides align on the
  quantum, not on phrases. Stop and start once from either side, or keep
  `link_quantum` equal to the peer's bar length.
- **Build fails in `rusty_link`.** The bundled Link SDK is C++ and needs
  `cmake`, a C++ compiler (`g++` or `clang++`) and `libclang` for bindgen.
  A killed build can leave a stale `CMakeCache.txt` under
  `target/*/build/rusty_link-*/out/build`; rerunning the build recovers.
  For a Link-free build see the License section of `README.md`.

## Where it lives

| Piece | File |
|---|---|
| `LinkSync` wrapper over `rusty_link::AblLink`, `LinkSnapshot` | `crates/vibelang-core/src/link.rs` |
| Transport time source, anchor, log lines | `crates/vibelang-core/src/handlers/transport.rs` |
| `TransportMessage::SetLink { enabled, quantum }` | `crates/vibelang-core/src/message.rs` |
| `State::link: LinkStatus { enabled, peers, quantum }`, `State::script_tempo` | `crates/vibelang-core/src/state.rs` |
| Script `link_enabled` / `link_quantum`, reload diff `link_changed` | `crates/vibelang-core/src/reload/{script_state.rs,diff.rs,mod.rs}` |
| Rhai `link()`, `link_quantum()` | `crates/vibelang-rhai/src/api/global.rs` |
| CLI `--link`, `--link-quantum` | `crates/vibelang-cli/src/main.rs` |
| HTTP `GET/PATCH /transport`, `LinkState` | `crates/vibelang-http/src/routes/transport.rs`, `models.rs` |
| Integration tests with a second in-process peer | `crates/vibelang-core/tests/link_integration.rs`, `crates/vibelang-http/tests/transport_link_http.rs` |
| Demo | `examples/link_demo.vibe` |
