# Looper how-to

One `looper(name)` declaration covers two flavours that share a state
machine and a control surface:

| Source | What is recorded | What plays back |
|---|---|---|
| `.source(midi_device(..))` | MIDI notes from a device (optionally one channel) | a looper-owned pattern on the `.to(voice)` target |
| `.source(voice(..))` / `.source(group(..))` | audio from a voice port or a group bus | a stdlib `looper_audio` voice named after the looper |

Control is either **auto** (hands-free: the first note or the first sound
starts a take, `silence` bars of quiet or a fixed `.bars(n)` close it —
the classic `midi_device(..).looper()` behaviour, now for audio too) or
**MIDI buttons**: a single footswitch, or one button per action.
An audio looper with buttons *and* an explicit `.threshold(db)` does both: sound
starts a take while it is idle, the buttons control it, and clearing re-arms it.

Audio loopers work in every native build. MIDI sources and button bindings
(`.source(midi_device(..))`, `.control(...)`, `.record(...)`, ...) need the
`midi` feature; a MIDI-free build still registers `looper(...)` and drives
hands-free audio loopers (`Auto`: sound starts, silence or `.bars(n)`
closes) from a small looper driver instead of the MIDI handler. These
native candidate examples are not hardware or cleanup qualification. There are no separate audio/MIDI looper constructors.

Bar capture, silence windows, snapping, and reported `loop_bars` use the
runtime time signature in quarter-note beats: 3/4 and 6/8 both have 3 beats
per bar; 4/4 has 4. Tempo and explicit `.quantize(beats)` stay in quarter-note
beats. Meter regressions are authored; execution and hardware checks remain pending.

## Script surface

```rhai
// Line-in loop on a sustain pedal (CC64), Boss-style single footswitch.
let pedal = midi_device("MPK mini 3");
looper("bass_loop")
    .source(voice("bass_in"))          // audio: voice port "out" (or .source(v, "port"), .source(group("x")))
    .control(pedal.pedal(64))          // footswitch: CC pressed at value >= 64
    .max_seconds(60)                   // ring buffer size (default 60 s)
    .to(group("master/bass"));         // or .apply() for the default (current group) routing

// One pad per action; knobs for feedback and level.
let mpd = midi_device("MPD232");
looper("bass_loop")
    .source(voice("bass_in"))
    .record(mpd.button(36)).play(mpd.button(37)).stop(mpd.button(38))
    .overdub(mpd.button(39)).clear(mpd.button(40)).undo(mpd.button(41))
    .feedback(mpd.cc_button(22))       // CC → overdub feedback 0..1
    .level(mpd.cc_button(12))          // CC → loop level 0..1
    .bars(4)                           // fixed length; .free() = no bar snapping
    .apply();

// MIDI source with the same buttons.
looper("keys_loop")
    .source(midi_device("CASIO")).channel(1)
    .control(pedal.pedal(64))
    .quantize(0.125)
    .to(voice("lead_synth"));

// Unchanged sugar: auto (silence-detecting) MIDI looper.
midi_device("CASIO").looper().channel(1).silence(2.0).quantize(0.125).to(voice("lead_synth"));

// Hands-free line-in looper: no .control() → sound starts the take,
// one bar of quiet closes it; thresholds in dBFS.
looper("bass_loop")
    .source(voice("bass_in"))
    .silence(1).threshold(-40).silence_threshold(-50)
    .apply();
looper("bass_4bar").source(voice("bass_in")).bars(4).apply();   // sound starts, closes after 4 bars
```

| Builder method | Meaning |
|---|---|
| `.source(midi_device)` | capture MIDI notes; `.channel(1-16)` filters |
| `.source(voice)` / `.source(voice, "port")` / `.source(group)` | capture audio from a port / group bus |
| `.control(sw)` / `.footswitch(sw)` | single-button control (see below) |
| `.record(sw)` `.play(sw)` `.stop(sw)` `.overdub(sw)` `.clear(sw)` `.undo(sw)` | dedicated buttons |
| `.feedback(sw)` / `.feedback(0.8)` | CC-bound or static overdub feedback (audio) |
| `.level(sw)` | CC-bound playback level (audio) |
| `.bars(n)` / `.free()` | fixed bar count / no snapping (default: performer-defined, snapped to whole bars) |
| `.quantize(beats)` | grid for recorded MIDI notes; `0` turns off, positive minimum 0.0625 beats |
| `.silence(bars)` | auto mode: bars of quiet that close the take (default 1) |
| `.threshold(db)` / `.silence_threshold(db)` | auto mode, audio: onset / quiet levels in dBFS (defaults -40 / -50, hysteresis) |
| `.lookback(secs)` | auto mode, audio, `.free()` only: pre-roll kept before the onset (default 0.1 s) |
| `.max_seconds(s)` | audio ring buffer (sized for 48 kHz) |
| `.stereo()` / `.mono()` | override the auto-detected channel count |
| `.to(voice)` | MIDI: playback voice (required) |
| `.to(group)` / `.apply()` | audio: destination group / default routing |

Bindings come from `device.pedal(cc)` (alias `cc_button`; pressed at
value >= 64) or `device.button(note)` (note number or name). Both take
`.channel(1-16)` and `.latching()` (for pedals that toggle 127/0 instead
of following the foot). Control CCs and notes are consumed by the looper
and never reach `map_cc` / keyboard routes.

## Control semantics

Footswitch (`.control`), Boss RC-1 order:

| Phase | tap | double tap | hold 1 s |
|---|---|---|---|
| idle | record | – | clear |
| recording | close loop → playing | close loop → stopped | clear |
| playing | overdub | stop | clear |
| overdubbing | back to playing | MIDI: drop the pass; audio: keep the layer; stop | clear |
| stopped | play (on the bar) | – | clear |

Dedicated buttons react to presses only. `record` while recording closes
the take; `play` while recording closes it too; `overdub` while stopped
plays and overdubs; `undo` reverts the last overdub pass (MIDI only).

### Auto mode

Without any binding the looper is hands-free, exactly like the old
MIDI looper:

* **MIDI**: the first note-on starts a bar-aligned take; a note during
  playback starts the next take.
* **Audio**: the `looper_audio*` synthdef follows channel magnitudes (so
  antiphase stereo does not cancel onset detection in source) and
  reports "sound" above `threshold` and "silence" below
  `silence_threshold` (a `SendTrig`, id 100, forwarded by the backend to
  the looper manager). The first sound while idle starts a take on the
  nearest bar (`.free()`: `lookback` seconds before the onset). Sound
  while a loop plays is the performer playing along and is ignored;
  clear the loop (transport stop, reload, or a bound `clear`) to record
  again.
* The take closes after `silence` bars of quiet, on the bar the sound
  ended on (a decay spilling up to an eighth of a bar past a bar line
  still counts as ending on it; `.free()` keeps `lookback` seconds of
  tail), or by itself after `.bars(n)` regardless of silence.

Auto mode and buttons are exclusive per looper: adding any binding turns
auto off.

## Timing rules

* Takes start and close on the **nearest bar line**. A tap up to half a
  bar late is back-dated (audio: through the ring buffer's pre-roll;
  MIDI: the take start is the previous bar), a tap early waits for the
  bar. Re-recording over an existing audio loop has no fresh pre-roll, so
  it starts at the live scheduled edge and measures its new length from
  that edge. `.free()` disables snapping; when the transport is stopped
  every transition is immediate.
* `.bars(n)` closes the take by itself after `n` bars.
* Audio loop points are sent as time-tagged `/n_set` bundles at least
  20 ms ahead, so they land on the bar to within one control block
  (~1.3 ms at 48 kHz).
* Loops longer than `max_seconds` are truncated to the largest whole-bar
  count that fits (a warning is logged).

## Audio engine

`looper("x").source(voice(..))` materialises:

* a voice `x` running `looper_audio` (mono) or `looper_audio_stereo`
  (chosen from the source port width; override with `.mono()/.stereo()`),
  with its `in` input patched from the source and `out` routed to the
  target group;
* a named buffer `x_buf` (`allocate_buffer`, so it survives hot reload).

The runtime drives the voice's params; the contract is documented at the
top of `stdlib/processors/loopers/looper_audio.vibe` (`rec`, `play`,
`overdub`, `clear`, `offset`, `head`, `feedback`, `level`, `threshold`,
`silence_threshold`). Because the voice is
a running voice on a named buffer, the loop survives script edits that
do not change the looper or the synthdef body. The dry signal keeps its
own routing; the looper only outputs the loop.

`examples/looper_audio_selftest.vibe` drives the synthdef from a kr
"hands" voice without any MIDI, `examples/looper_auto_selftest.vibe`
exercises the hands-free path through the real builder, and
`examples/looper_pedal.vibe` is the practical pedal setup.

## MIDI engine

* **Auto**: unchanged behaviour — first note starts a bar-aligned take,
  `silence` bars of quiet closes it, the loop length rounds to whole bars
  and the pattern starts on the grid; a note during playback starts the
  next take.
* **Explicit**: `record` starts a take on the nearest bar, the close is
  scheduled (or back-dated) the same way as audio. Notes always pass
  through to the voice; they are captured only while recording or
  overdubbing.
* **Overdub** captures notes relative to the loop origin and merges them
  into the pattern on every loop boundary (`PatternMessage::Replace`, an
  in-place content swap). Ending the pass merges the rest; `undo`
  restores the content from before the pass (one level).
* `stop` keeps the pattern config; `play` re-creates it on the grid.

## Reload, transport, hot-plug

* Reload keeps instances whose config is unchanged (phase, take, pattern,
  audio loop). A changed or removed looper stops its pattern / silences
  and clears its audio voice first.
* Transport **stop** discards an open take (releasing held keys) and
  pauses audio loops; transport **start** resumes audio loops that were
  playing, on the bar. MIDI loops follow the pattern's own stop/resume.
* Unplugging a MIDI *source* device resets that looper (notes released,
  pattern stopped); unplugging a *control-only* device just forgets
  button state and audio loops keep playing.

## Status

`GET /loopers` lists every looper with `phase` (`idle`, `recording`,
`playing`, `overdubbing`, `stopped`), `has_loop`, `loop_beats`,
`loop_bars` and `source` (`midi` / `audio`). The snapshot lives in
`State::loopers` and is refreshed by the MIDI handler tick. For a
fixed-bar take, `has_loop` remains false until its scheduled close lands.

## Limitations

* Audio loopers have no undo (one buffer). `undo` is MIDI-only, and a
  double-tap while overdubbing stops but cannot remove audio already
  written by that pass.
* The ring pre-roll for back-dated starts only exists while no loop is
  present: re-recording over an existing loop starts at the tap itself.
* Buffer sizing assumes 48 kHz; at 96 kHz `max_seconds` is effectively
  halved.
* No input-latency compensation yet; the loop is aligned to when the
  audio reached scsynth, not to when the string was plucked. Auto-mode
  onset detection adds the amplitude follower's 5 ms attack on top, which
  only matters in `.free()` mode (bar modes snap to the bar anyway).
* A `.bars(n)` auto take needs a running transport: sound that is already
  present while the transport is stopped starts the take on the first bar
  after the transport starts.
* Auto mode has no re-trigger while a loop plays: bar-locked audio loops
  cannot tell the performer from the loop, so a new take needs a clear.
* Changing the `looper_audio` synthdef body re-instantiates the node and
  drops the loop (the buffer survives).

Source: `crates/vibelang-core/src/looper/` (manager, `control.rs`
gesture decoder, `midi_engine.rs`, `audio_engine.rs`),
`crates/vibelang-rhai/src/api/looper.rs` (builder),
`crates/vibelang-std/stdlib/processors/loopers/looper_audio.vibe`.
