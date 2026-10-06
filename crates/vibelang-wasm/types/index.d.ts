/**
 * Hand-written TypeScript declarations for `vibelang-wasm`.
 *
 * The wasm-pack auto-generated declarations type the result of every async
 * Rust function as `any`. This file mirrors the wasm-bindgen surface exposed
 * from `crates/vibelang-wasm/src/lib.rs` with concrete types, so TypeScript
 * consumers (e.g. modular-hub) catch breaking changes at type-check time.
 *
 * Keep this file in sync with `src/lib.rs` whenever the public surface
 * changes — wasm-pack will not regenerate it. Source declarations do not qualify
 * stale generated pkg files. WASM is not a qualified 0.5.0 shipping artifact;
 * fresh generation and browser/worker/package gates require separate verification.
 */

/* ----------------------------- result types ----------------------------- */

/** Syntax-only result. No evaluation, import resolution, counts, or live effects. */
export interface VibelangSyntaxResult {
  success: boolean;
  error: string | null;
}

/**
 * Mirrors Rust ExecutionResult. Counts describe evaluated script state, not
 * created live entities. Runtime success acknowledges delivery only: queued
 * application remains pending and may fail later while tick() processes it.
 * There is no application-completion receipt on this API.
 *
 * Legacy VibelangEngine.execute evaluates without requesting live delivery.
 */
export interface VibelangResult {
  success: boolean;
  /** True when script evaluation completed, including on delivery failure. */
  evaluated: boolean;
  delivery: 'not_requested' | 'queued' | 'failed';
  application: 'not_requested' | 'pending';
  /** Populated when success is false. */
  error: string | null;
  groups: number;
  voices: number;
  patterns: number;
  melodies: number;
  /** Evaluated tempo in BPM, or 120 when evaluation did not complete. */
  tempo: number;
}

/**
 * Compiled synthdef payload returned by `getSystemSynthdefs` and
 * `VibelangEngine#getSynthdefs`. The `data` field is the raw SuperCollider
 * synthdef bytes — pass straight to the JS bridge's `loadSynthdef`.
 *
 * `Vec<u8>` is serialized by `serde-wasm-bindgen` as a plain `number[]` by
 * default; consumers should treat it as a byte array regardless.
 */
export interface VibelangCompiledSynthdef {
  name: string;
  data: Uint8Array | number[];
}

/**
 * Error shape thrown across the wasm boundary. `wasm_bindgen` rejects
 * promises with a `JsValue` that is constructed via `JsValue::from_str`,
 * so consumers see a string in most cases — but TS code should treat it
 * as `unknown` and check at the call site. This interface is provided
 * for the cases where the bridge wraps the rejection in an Error-like.
 */
export interface VibelangError {
  message: string;
  name?: string;
  stack?: string;
}

/* ----------------------------- bridge surface --------------------------- */

/**
 * The JS-side bridge that wasm calls into for SuperSonic communication.
 *
 * The runtime looks up `globalThis.vibelangBridge` and invokes `loadSynthdef`.
 * Embedders must define `globalThis.vibelangBridge` before calling runtime.execute.
 */
export interface VibelangBridge {
  /** True when the backend can receive messages; false rejects live execution. */
  isReady(): boolean;
  /**
   * Send a compiled synthdef to SuperSonic. Called once per user synthdef
   * and effect on each runtime execute invocation. System definitions are
   * initialized separately.
   *
   * Resolve when delivery succeeds; reject on failure. The supplied bridge
   * resolves after sending /d_recv, without a backend application receipt.
   * Synchronous throws and promise rejections become execution failures.
   */
  loadSynthdef(name: string, data: Uint8Array): Promise<void>;
}

declare global {
  interface Window {
    /**
     * Optional global bridge that the wasm runtime calls into. Must be
     * assigned before `VibelangRuntime#execute` is invoked.
     */
    vibelangBridge?: VibelangBridge;
  }
}

/* ----------------------------- runtime class ---------------------------- */

/**
 * Native VibeLang runtime running in WASM.
 *
 * Lifecycle:
 *   1. `new VibelangRuntime()` — clears synthdef registries.
 *   2. `await runtime.init()` — wires up the WebScsynth backend; must be
 *      called once after SuperSonic is ready.
 *   3. `await runtime.execute(script)` — evaluates and queues script state.
 *   4. Drive `runtime.tick()` ~60Hz via requestAnimationFrame.
 *   5. `await runtime.start()` / `runtime.stop()` to control transport.
 */
export class VibelangRuntime {
  constructor();

  /**
   * Free the underlying wasm allocation. Auto-called via `using` /
   * `Symbol.dispose` if the consumer opts into explicit resource management.
   */
  free(): void;
  [Symbol.dispose](): void;

  /**
   * Wire up the WebScsynth backend. Idempotent — subsequent calls are no-ops.
   * Rejects with a string if the backend or builtins fail to load.
   */
  init(): Promise<void>;

  /**
   * Check syntax without evaluation, resolving imports, or changing live state.
   * This static method borrows no runtime, including during an async tick.
   * Available before init() and during playback. Syntax success does not prove
   * that function calls, imports, or other evaluation-time behavior will succeed.
   */
  static checkSyntax(script: string): VibelangSyntaxResult;

  /**
   * Evaluate, deliver synthdefs/effects, and enqueue state for later ticks.
   * Evaluation, uninitialized runtime/unready bridge, bridge throws/rejections, and enqueue
   * failures return success:false with error. Delivery failure may follow some
   * successful definition sends; no atomic rollback is promised.
   * success:true means delivery:queued and application:pending, not completion.
   */
  execute(script: string): Promise<VibelangResult>;

  /**
   * Drive the scheduler. Call ~60 times per second (e.g. via
   * `requestAnimationFrame`).
   */
  tick(): Promise<void>;

  /** Queue transport start. Rejects if uninitialized or enqueue fails. */
  start(): Promise<void>;

  /** Queue transport stop. Rejects if uninitialized or enqueue fails. */
  stop(): Promise<void>;

  /** Queue transport stop; this method does not free all backend synths. */
  stopAll(): Promise<void>;

  /** True once `init()` has resolved successfully. */
  isInitialized(): boolean;

  /**
   * All built-in system synthdefs (param routers, link audio, etc.) plus
   * the `system_link_audio` synthdef. The embedder is responsible for
   * passing each one to `VibelangBridge#loadSynthdef` before calling
   * `execute`.
   */
  static getSystemSynthdefs(): VibelangCompiledSynthdef[];

  /** MIDI note number for a note name (e.g. `"C4"` → 60). Returns `-1` on parse failure. */
  static parseNote(note: string): number;

  /** dB → linear amplitude (10 ^ (db / 20)). */
  static dbToAmp(db: number): number;

  /** Linear amplitude → dB (20 * log10(amp)). */
  static ampToDb(amp: number): number;
}

/* ----------------------------- legacy engine ---------------------------- */

/**
 * Legacy evaluation-only engine kept for backwards compatibility. Prefer
 * `VibelangRuntime` for new code. This will be removed once consumers
 * have migrated.
 */
export class VibelangEngine {
  constructor();
  free(): void;
  [Symbol.dispose](): void;

  /** Evaluate only; delivery and application both remain not_requested. */
  execute(script: string): VibelangResult;
  getSynthdefs(): VibelangCompiledSynthdef[];
  static getSystemSynthdefs(): VibelangCompiledSynthdef[];
  clearSynthdefs(): void;

  static parseNote(note: string): number;
  static dbToAmp(db: number): number;
  static ampToDb(amp: number): number;
}

/* ----------------------------- module functions ------------------------- */

/** Install the panic hook. wasm-pack also calls this via `#[wasm_bindgen(start)]`. */
export function init_panic_hook(): void;

/** Log a string to the browser console. */
export function log(message: string): void;

/** The vibelang-wasm crate version (from `CARGO_PKG_VERSION`). */
export function version(): string;

/* ----------------------------- module init ------------------------------ */

export type InitInput =
  | RequestInfo
  | URL
  | Response
  | BufferSource
  | WebAssembly.Module;

export type SyncInitInput = BufferSource | WebAssembly.Module;

/** Output of synchronous module init — surface kept opaque on purpose. */
export interface InitOutput {
  readonly memory: WebAssembly.Memory;
  readonly [exportName: string]: unknown;
}

/** Synchronously instantiate the wasm module. */
export function initSync(
  module: { module: SyncInitInput } | SyncInitInput,
): InitOutput;

/**
 * Default export — fetches and instantiates the wasm module. Pass the URL
 * to your `vibelang_wasm_bg.wasm` file (or a `RequestInfo`/`Response`).
 */
export default function __wbg_init(
  module_or_path?:
    | { module_or_path: InitInput | Promise<InitInput> }
    | InitInput
    | Promise<InitInput>,
): Promise<InitOutput>;
