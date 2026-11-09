# vibelang-dsp

SynthDef generation and UGen DSL for VibeLang.

## Overview

`vibelang-dsp` provides the synthesis definition layer for VibeLang. It enables creating SuperCollider-compatible SynthDefs using a Rust DSL that's also exposed to Rhai scripts.

Key features:

- **Graph IR** - Intermediate representation for synthesis graphs
- **UGen Library** - 100+ SuperCollider UGens as Rust functions
- **Binary Encoder** - Encodes graphs to SuperCollider's scsyndef format
- **Rhai Integration** - Full API available in `.vibe` scripts

## Architecture

```
┌─────────────────────────────────────────┐
│          define_synthdef()              │
│       (Rhai or Rust closure)            │
└────────────────┬────────────────────────┘
                 │
                 ▼
┌─────────────────────────────────────────┐
│           GraphBuilder                  │
│  (Thread-local active builder pattern)  │
└────────────────┬────────────────────────┘
                 │
                 ▼
┌─────────────────────────────────────────┐
│             GraphIR                     │
│    (UGens, Inputs, Parameters)          │
└────────────────┬────────────────────────┘
                 │
                 ▼
┌─────────────────────────────────────────┐
│         encode_synthdef()               │
│    (Binary scsyndef format)             │
└─────────────────────────────────────────┘
```

## Key Modules

### `graph/` - Synthesis Graph IR

Core types for representing synthesis graphs:

```rust
use vibelang_dsp::graph::{Rate, GraphIR, UGenNode};

// Rates: Scalar < Control < Audio
let rate = Rate::Audio;

// Build graphs with the builder pattern
```

### `rhainodes/` - NodeRef Operations

`NodeRef` wraps graph nodes with operator overloading:

```rust
use vibelang_dsp::NodeRef;

// Arithmetic operations create new graph nodes
let mixed = osc1 + osc2;
let scaled = osc * 0.5;
let detuned = freq * 1.01;
```

### `builder/` - SynthDef Builder

Create synthdefs with closures:

```rust
use vibelang_dsp::SynthDef;

let synthdef = SynthDef::new("my_synth")
    .param("freq", 440.0)
    .param("amp", 0.5)
    .body(|freq, amp| {
        let osc = sin_osc_ar(freq);
        osc * amp
    });
```

### `ugens/` - UGen Library

Auto-generated from `ugen_manifests/*.json`:

```rust
// Oscillators
sin_osc_ar(freq)
saw_ar(freq)
pulse_ar(freq, width)

// Filters
rlpf_ar(input, freq, q)
rhpf_ar(input, freq, q)
moog_ff_ar(input, freq, gain)

// Envelopes
env_gen_ar(env, gate)

// Delays & Effects
delay_l_ar(input, max_delay, delay_time)
comb_l_ar(input, max_delay, delay_time, decay)

// And 100+ more...
```

### Generated registration and build resources

The generator retains the original Rust wrappers and emits one immutable binding
per UGen/rate: ordered input names, numeric ranges, default values and their
sources, positional/Array exposure, and a constructor calling that wrapper.
`helpers::register_ugen_binding` and the shared invocation path use these
bindings for every overload. The 5,962 signatures per profile share 25 typed
bridge shapes per return type (NodeRef or Dynamic), plus the raw Array bridge.
Adding a UGen does not create a new typed adapter closure for each overload.

Rhai 1.23.6's `register_fn` supplies Pure/no-context/nonvolatile behavior and
parameter/return metadata. Its `register_raw_fn` supplies Method/context/volatile
behavior without typed metadata, so it remains confined to the existing Array
path. Strict positional arguments after position 16 retain `f64` matching; v1
retains its all-Dynamic high-arity metadata and existing dispatch limitations.
Registration order, numeric validation, omission diagnostics, and custom graph
lowerings remain part of the compatibility contract.

`ugen_runtime_boundaries` pins wrapper bytes, complete descriptor/default/range
metadata and both installed signature-type catalogues to independently retained
pre-refactor expectations. The library tests compare shared-adapter graphs and
returns with the original wrappers. The xtask metadata test compares installed
parameters, returns and signatures with the accepted v1/v2 catalogues. Existing
high-arity, pseudo-UGen and binary graph tests remain required.

For resource comparisons, first commit a clean source checkpoint, then run
`cargo run --locked --release -j2 -p xtask -- public-api generate` with the normal
production profile/features/toolchain and `CARGO_INCREMENTAL=0`. On the development
host this must run inside the existing whole-lock verification wrapper with its
quota, thermal, workload, memory, disk and indexing restoration safeguards; this
command alone is not the host admission procedure. Follow with the focused DSP
and metadata tests in that same bounded window. Preserve command stdout/stderr,
exit status, elapsed time, sampled per-compiler RSS and scope peak memory, source
commit/tree, target-cache state, toolchain/features and cleanup receipts. Keep
failed peaks separate from completed build demand. CI's existing workspace tests
exercise the regressions, but its debug build timing is not a production resource
baseline. No resource improvement or new threshold is established until an
admitted optimized build completes; generated line counts cannot establish it.

### `helpers/` - High-Level DSP Functions

```rust
use vibelang_dsp::helpers::*;

// Envelope generation
let env = env_adsr(0.01, 0.1, 0.7, 0.3);
let eg = env_gen(env, gate, 2.0);  // done_action=2

// Signal utilities
let sum = mix(vec![osc1, osc2, osc3]);
let channels = channels(stereo_ugen, 2);

// Audio I/O
let input = in_ar(0);
replace_out_ar(0, output);
```

### `encoder/` - Binary Encoding

```rust
use vibelang_dsp::encode_synthdef;

let graph_ir = synthdef.build()?;
let binary = encode_synthdef("name", &graph_ir)?;
// binary is SuperCollider-compatible scsyndef format
```

## Rhai API

In `.vibe` scripts:

```rhai
define_synthdef("bass")
    .param("freq", 110.0)
    .param("amp", 0.5)
    .param("gate", 1.0)
    .body(|freq, amp, gate| {
        let osc = saw_ar(freq) + saw_ar(freq * 1.01);
        let filt = rlpf_ar(osc, 800.0, 0.3);

        let env = env_adsr(0.01, 0.1, 0.5, 0.2);
        let env = NewEnvGenBuilder(env, gate)
            .with_done_action(2.0)
            .build();

        filt * env * amp
    });
```

## Build System

UGens are generated at build time from JSON manifests:

```
ugen_manifests/
├── oscillators.json
├── filters.json
├── envelopes.json
├── delays.json
└── ...
```

The `build.rs` script generates `src/ugens/generated.rs` containing all UGen wrapper functions.

Manifest entries may set `"channel_count_input": "numChannels"` for UGens whose public channel-count argument is compile-time shape metadata. Generated wrappers keep that argument in the documented call signature, omit it from the encoded server input list, and use it as both the UGen output count and special index.

The canonical DSP JSON also owns the bytes of the 24-category UGen catalogues
packaged in the LSP and VS Code extension. Current API/artifact/contract generation
authenticates all source inputs before synchronizing those copies, then records
their canonical identities in every current receipt. Only the exact reviewed
legacy catalogue bytes may be migrated during generation; checks require canonical
bytes. Missing or extra packaged categories and edits to either consumed copy
fail authentication. Regenerate through `scripts/public-artifacts.sh`; do not
refresh source baselines to accommodate generated copies.
The existing Node UGen helper follows the same authenticated copy contract;
it no longer filters definitions or rewrites function annotations. Editor
provenance receipts are generated outputs whose identities are checked with
their artifacts, rather than hashed recursively as source inputs.

## Adding New UGens

1. Add to appropriate manifest in `ugen_manifests/`
2. Rebuild - the UGen will be available in Rust and Rhai

## Dependencies

- **rhai** - Scripting integration
- **byteorder** - Binary encoding

## License

MIT OR Apache-2.0
