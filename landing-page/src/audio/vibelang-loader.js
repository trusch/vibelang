/**
 * VibeLang WASM Loader
 *
 * This module handles loading and initializing the VibeLang WASM module
 * and provides a high-level API for the Playground component.
 *
 * Uses the native Rust runtime and scheduler compiled to WASM.
 * The tick() method drives the scheduler via requestAnimationFrame.
 */

/** Create an isolated loader with replaceable module/frame adapters for embedders and tests. */
export function createVibelangLoader({
  loadWasm = () => import('vibelang-wasm'),
  loadAudioBridge = () => import('./supersonic-bridge'),
  getBridge = () => globalThis.vibelangBridge,
  requestFrame = callback => globalThis.requestAnimationFrame(callback),
  cancelFrame = id => globalThis.cancelAnimationFrame(id)
} = {}) {
  // Module references
  let vibelangWasm = null;
  let vibelangRuntime = null;
  let isInitialized = false;
  let audioEnabled = false;
  let isPlaying = false;
  let animationFrameId = null;

  // Try to import SuperSonic bridge (may not be available)
  let supersonicBridge = null;

  /**
   * Initialize VibeLang and optionally SuperSonic.
   * @param {Object} options - Configuration options
   * @param {boolean} options.enableAudio - Whether to enable audio (requires SuperSonic)
   * @returns {Promise<{audioEnabled: boolean, audioError?: string|null}>}
   */
  async function initVibelang(options = {}) {
    const { enableAudio = true } = options;
    if (isInitialized && (!enableAudio || audioEnabled)) {
      return { audioEnabled };
    }

    if (!isInitialized) {
      const wasmModule = await loadWasm();
      await wasmModule.default();
      vibelangWasm = wasmModule;
      vibelangRuntime = new wasmModule.VibelangRuntime();
      isInitialized = true;
    }

    let audioError = null;
    if (enableAudio) {
      try {
        supersonicBridge = await loadAudioBridge();
        await supersonicBridge.initSupersonic();
        const systemSynthdefs = vibelangWasm.VibelangRuntime.getSystemSynthdefs();
        for (const synthdef of systemSynthdefs) {
          await getBridge().loadSynthdef(synthdef.name, new Uint8Array(synthdef.data));
        }
        await vibelangRuntime.init();
        audioEnabled = true;
      } catch (error) {
        audioError = error?.message || String(error);
        audioEnabled = false;
        console.warn('Audio initialization failed; syntax checking remains available:', audioError);
      }
    }
    return { audioEnabled, audioError };
  }

  /**
   * The tick loop that drives the native scheduler.
   * Called via requestAnimationFrame when playing.
   */
  let tickCount = 0;
  async function tickLoop() {
    if (!isPlaying || !vibelangRuntime) {
      console.log('[VibeLang] Tick loop stopped - isPlaying:', isPlaying, 'runtime:', !!vibelangRuntime);
      animationFrameId = null;
      return;
    }

    // Log first few ticks
    if (tickCount < 5) {
      console.log('[VibeLang] tick', tickCount);
      tickCount++;
    }

    // Tick the native runtime
    await vibelangRuntime.tick();

    // Schedule next tick
    animationFrameId = requestFrame(tickLoop);
  }

  /**
   * Check syntax without evaluation, import resolution, or live delivery.
   * Useful for syntax checking before running.
   *
   * @param {string} script - The VibeLang script to compile
   * @returns {Promise<{success: boolean, error: string|null}>}
   */
  async function compileScript(script) {
    if (!isInitialized) {
      throw new Error('VibeLang not initialized. Call initVibelang() first.');
    }

    if (typeof vibelangWasm.VibelangRuntime.checkSyntax !== 'function') {
      throw new Error('WASM module lacks checkSyntax; a freshly generated module is required.');
    }
    const result = vibelangWasm.VibelangRuntime.checkSyntax(script);
    return { success: result.success, error: result.error || null };
  }

  /**
   * Execute a VibeLang script.
   *
   * Success acknowledges queued delivery, with asynchronous application pending.
   * Counts describe the evaluated script, not the live backend state.
   * This follows the native CLI's seamless reload pattern:
   * - Transport starts once and continues running
   * - Script execution only sends ReloadMessage::Apply
   * - The diff mechanism handles updating entities seamlessly
   *
   * @param {string} script - The VibeLang script to execute
   * @param {{files: Object<string,string>, entry?: string}} [project] - Run a
   *   multi-file project instead: files maps project-relative paths to source.
   * @returns {Promise<ExecutionResult>}
   */
  async function executeScript(script, project) {
    if (!isInitialized) {
      throw new Error('VibeLang not initialized. Call initVibelang() first.');
    }

    const failure = (error, result = {}) => ({
      success: false,
      error: error?.message || String(error),
      evaluated: result.evaluated === true,
      delivery: result.delivery || 'failed',
      application: result.application || 'not_requested',
      stats: result.evaluated ? scriptStats(result) : null,
      audioEnabled
    });

    if (!audioEnabled || !vibelangRuntime.isInitialized()) {
      return failure('Audio runtime unavailable. Initialize audio before running a script.');
    }

    let result;
    try {
      await supersonicBridge.resumeAudio();
      result = project
        ? await vibelangRuntime.executeProject(project.files, project.entry || 'main.vibe')
        : await vibelangRuntime.execute(script);
    } catch (error) {
      return failure(error);
    }
    if (!result.success) {
      return failure(result.error || 'Script execution failed', result);
    }
    if (!result.evaluated || result.delivery !== 'queued' || result.application !== 'pending') {
      return failure('WASM module lacks the execution delivery contract; a freshly generated module is required.');
    }

    if (!isPlaying) {
      try {
        await vibelangRuntime.start();
      } catch (error) {
        // Script delivery already succeeded; transport delivery is a separate failure.
        return failure(error, result);
      }
      isPlaying = true;
      tickCount = 0;
      if (!animationFrameId) {
        animationFrameId = requestFrame(tickLoop);
      }
    }

    return {
      success: true,
      error: null,
      evaluated: result.evaluated,
      delivery: result.delivery,
      application: result.application,
      stats: scriptStats(result),
      audioEnabled
    };
  }

  /**
   * Evaluate a multi-file project without touching audio.
   *
   * Returns the evaluation outcome and a summary with one canonical line per
   * named thing in the project (`pattern:pulse`, `voice:kick`, ...). Two
   * projects that declare a thing identically have the same line for it,
   * which is what lesson checks compare.
   *
   * @param {Object<string,string>} files
   * @param {string} [entry]
   * @returns {{success: boolean, error: string|null, summary: Object<string,string>}}
   */
  function evaluateProject(files, entry = 'main.vibe') {
    if (!isInitialized) {
      throw new Error('VibeLang not initialized. Call initVibelang() first.');
    }
    const engine = new vibelangWasm.VibelangEngine();
    try {
      const result = engine.executeProject(files, entry);
      const summary = result.summary instanceof Map ? Object.fromEntries(result.summary) : (result.summary || {});
      return { success: result.success === true, error: result.error || null, summary };
    } finally {
      engine.free();
    }
  }

  /**
   * Stop all audio.
   */
  async function stopAll() {
    console.log('[VibeLang] stopAll() called');
    isPlaying = false;

    // Cancel animation frame
    if (animationFrameId) {
      cancelFrame(animationFrameId);
      animationFrameId = null;
    }

    // Stop the native runtime (transport only - reload handles entity cleanup)
    if (audioEnabled && vibelangRuntime) {
      console.log('[VibeLang] Stopping runtime...');
      await vibelangRuntime.stopAll();
    }

    // Panic - free all running synths to stop any lingering notes
    if (supersonicBridge) {
      console.log('[VibeLang] Calling panic()...');
      await supersonicBridge.panic();
      console.log('[VibeLang] panic() completed');
    } else {
      console.log('[VibeLang] supersonicBridge is null, cannot panic');
    }
  }

  /**
   * Fully reset the VibeLang runtime.
   * This stops all audio, destroys the current runtime, and allows re-initialization.
   * Use this when switching between tutorials to ensure a clean slate.
   */
  async function resetRuntime() {
    console.log('[VibeLang] resetRuntime() called - performing full reset');

    // First stop everything
    await stopAll();

    // Free all nodes in scsynth to ensure clean state
    if (supersonicBridge && supersonicBridge.isSupersonicReady && supersonicBridge.isSupersonicReady()) {
      try {
        // The runtime creates its groups, links and voices in the root group
        // (0) and numbers them from 1000 again after a reset. Anything left
        // behind collides with the next runtime's node IDs and it stays
        // silent, so clear the root group, as the native CLI does on startup.
        // (SuperSonic rejects /clearSched; the transport is already stopped.)
        console.log('[VibeLang] Freeing all synths in scsynth...');
        await getBridge().sendOsc('/g_freeAll', [0]);
      } catch (e) {
        console.warn('[VibeLang] Could not free all nodes:', e);
      }
    }

    // Destroy the runtime instance
    if (vibelangRuntime) {
      console.log('[VibeLang] Destroying runtime instance...');
      vibelangRuntime = null;
    }

    // Reset initialization flag so next init creates fresh runtime
    isInitialized = false;
    audioEnabled = false;
    tickCount = 0;

    console.log('[VibeLang] Runtime reset complete - ready for re-initialization');
  }

  /**
   * Parse a note name to MIDI number.
   * @param {string} note - Note name (e.g., "C4", "A#3")
   * @returns {number} MIDI note number, or -1 if invalid
   */
  function parseNote(note) {
    if (!vibelangWasm) {
      return -1;
    }
    return vibelangWasm.VibelangRuntime.parseNote(note);
  }

  /**
   * Convert decibels to linear amplitude.
   * @param {number} db - Decibel value
   * @returns {number} Linear amplitude
   */
  function dbToAmp(db) {
    if (!vibelangWasm) {
      return Math.pow(10, db / 20);
    }
    return vibelangWasm.VibelangRuntime.dbToAmp(db);
  }

  /**
   * Convert linear amplitude to decibels.
   * @param {number} amp - Linear amplitude
   * @returns {number} Decibel value
   */
  function ampToDb(amp) {
    if (!vibelangWasm) {
      return 20 * Math.log10(amp);
    }
    return vibelangWasm.VibelangRuntime.ampToDb(amp);
  }

  /**
   * Get VibeLang version.
   * @returns {string}
   */
  function getVersion() {
    if (!vibelangWasm) {
      return 'unknown';
    }
    return vibelangWasm.version();
  }

  /**
   * Check if VibeLang is initialized and ready.
   * @returns {boolean}
   */
  function isReady() {
    return isInitialized;
  }

  /**
   * Check if audio playback is available.
   * @returns {boolean}
   */
  function isAudioEnabled() {
    return audioEnabled;
  }

  /**
   * Check if currently playing.
   * @returns {boolean}
   */
  function isPlaybackActive() {
    return isPlaying;
  }

  // Export types for TypeScript users
  /**
   * @typedef {Object} ExecutionResult
   * @property {boolean} success - Whether evaluation, script delivery and transport delivery succeeded
   * @property {boolean} evaluated - Whether script evaluation succeeded
   * @property {'not_requested'|'queued'|'failed'} delivery - Script delivery status
   * @property {'not_requested'|'pending'} application - Asynchronous script application status
   * @property {boolean} audioEnabled - Whether audio was initialized
   * @property {string|null} error - Error message if failed
   * @property {ExecutionStats|null} stats - Evaluated script statistics, also available on delivery failure
   */

  /**
   * @typedef {Object} ExecutionStats
   * @property {number} groups - Groups in evaluated script
   * @property {number} voices - Voices in evaluated script
   * @property {number} patterns - Patterns in evaluated script
   * @property {number} melodies - Melodies in evaluated script
   * @property {number} tempo - Tempo in BPM
   */

  function scriptStats(result) {
    return {
      groups: result.groups,
      voices: result.voices,
      patterns: result.patterns,
      melodies: result.melodies,
      tempo: result.tempo
    };
  }

  return { initVibelang, compileScript, executeScript, evaluateProject, stopAll, resetRuntime,
    parseNote, dbToAmp, ampToDb, getVersion, isReady, isAudioEnabled, isPlaybackActive };
}

export const { initVibelang, compileScript, executeScript, evaluateProject, stopAll, resetRuntime,
  parseNote, dbToAmp, ampToDb, getVersion, isReady, isAudioEnabled, isPlaybackActive
} = createVibelangLoader();
