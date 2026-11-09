/**
 * VibeLang Runtime Manager
 *
 * REST API client for communicating with a running VibeLang instance.
 * Handles auto-discovery, connection management, and all API calls.
 */

import * as vscode from 'vscode';
import {
    TransportState,
    TransportUpdate,
    Group,
    GroupUpdate,
    Voice,
    VoiceCreate,
    QueuedOperation,
    VoiceUpdate,
    Pattern,
    PatternUpdate,
    Melody,
    MelodyUpdate,
    Sequence,
    SequenceUpdate,
    Effect,
    EffectUpdate,
    Sample,
    SynthDef,
    ActiveFade,
    LiveState,
    SessionState,
    MeterLevels,
} from './types';

const DEFAULT_PORT = 1606;
const DEFAULT_HOST = 'localhost';
const POLL_INTERVAL = 500; // ms between state polls
const DEFAULT_CONNECTION_TIMEOUT = 2000; // ms
const DEFAULT_MAX_RETRIES = 10;
const DEFAULT_RETRY_DELAY = 300; // ms - initial retry delay
const MAX_RETRY_DELAY = 5000; // ms - cap for exponential backoff

export type ConnectionStatus = 'disconnected' | 'connecting' | 'connected' | 'error';

export interface RuntimeManagerOptions {
    host?: string;
    port?: number;
    autoConnect?: boolean;
    connectionTimeout?: number;
    maxRetries?: number;
    reconnectOnDisconnect?: boolean;
}

export interface MutationResponse {
    receipt: { schema_version: number; attempt_id: string; runtime_epoch: string;
        revision: string | null; state: { state: string; details?: { outcome?: string } } };
    related_receipts?: MutationResponse['receipt'][];
    legacy_result?: unknown;
}

export class MutationResponseError extends Error {
    constructor(message: string, public readonly mutation: MutationResponse,
        public readonly location: string | null, public readonly status: number) {
        super(message);
        this.name = 'MutationResponseError';
    }
}

export class RuntimeManager {
    private _host: string;
    private _port: number;
    private _status: ConnectionStatus = 'disconnected';
    private _pollTimer: NodeJS.Timeout | null = null;
    private _lastError: string | null = null;
    private _connectionTimeout: number;
    private _maxRetries: number;
    private _reconnectOnDisconnect: boolean;
    private _reconnectTimer: NodeJS.Timeout | null = null;
    private _isReconnecting = false;

    // Event emitters
    private _onStatusChange = new vscode.EventEmitter<ConnectionStatus>();
    private _onStateUpdate = new vscode.EventEmitter<SessionState>();
    private _onError = new vscode.EventEmitter<string>();

    public readonly onStatusChange = this._onStatusChange.event;
    public readonly onStateUpdate = this._onStateUpdate.event;
    public readonly onError = this._onError.event;

    // Cached state
    private _state: SessionState | null = null;

    constructor(options: RuntimeManagerOptions = {}) {
        this._host = options.host ?? DEFAULT_HOST;
        this._port = options.port ?? DEFAULT_PORT;
        this._connectionTimeout = options.connectionTimeout ?? DEFAULT_CONNECTION_TIMEOUT;
        this._maxRetries = options.maxRetries ?? DEFAULT_MAX_RETRIES;
        this._reconnectOnDisconnect = options.reconnectOnDisconnect ?? true;

        if (options.autoConnect !== false) {
            this.tryConnect();
        }
    }

    // ==========================================================================
    // Connection Management
    // ==========================================================================

    get status(): ConnectionStatus {
        return this._status;
    }

    get baseUrl(): string {
        return `http://${this._host}:${this._port}`;
    }

    get state(): SessionState | null {
        return this._state;
    }

    get lastError(): string | null {
        return this._lastError;
    }

    private setStatus(status: ConnectionStatus) {
        if (this._status !== status) {
            this._status = status;
            this._onStatusChange.fire(status);
        }
    }

    /**
     * Attempt to connect to the runtime with retry logic.
     * Uses exponential backoff between retries.
     * @param maxRetries Override the default max retries (use 0 for single attempt)
     */
    async tryConnect(maxRetries?: number): Promise<boolean> {
        const retries = maxRetries ?? this._maxRetries;
        this.setStatus('connecting');
        this._isReconnecting = false;

        let delay = DEFAULT_RETRY_DELAY;

        for (let attempt = 0; attempt <= retries; attempt++) {
            try {
                const transport = await this.getTransport();
                if (transport) {
                    this.setStatus('connected');
                    this.startPolling();
                    return true;
                }
            } catch (e) {
                this._lastError = e instanceof Error ? e.message : String(e);
            }

            // Don't delay after the last attempt
            if (attempt < retries) {
                await this.sleep(delay);
                // Exponential backoff with cap
                delay = Math.min(delay * 1.5, MAX_RETRY_DELAY);
            }
        }

        this.setStatus('disconnected');
        return false;
    }

    private sleep(ms: number): Promise<void> {
        return new Promise(resolve => setTimeout(resolve, ms));
    }

    disconnect() {
        this.stopPolling();
        this.cancelReconnect();
        this._isReconnecting = false;
        this.setStatus('disconnected');
        this._state = null;
    }

    private cancelReconnect() {
        if (this._reconnectTimer) {
            clearTimeout(this._reconnectTimer);
            this._reconnectTimer = null;
        }
    }

    private scheduleReconnect() {
        if (!this._reconnectOnDisconnect || this._isReconnecting) {
            return;
        }

        this._isReconnecting = true;
        this.cancelReconnect();

        // Wait a bit before attempting to reconnect
        this._reconnectTimer = setTimeout(async () => {
            if (this._status !== 'connected' && this._isReconnecting) {
                await this.tryConnect();
            }
            this._isReconnecting = false;
        }, DEFAULT_RETRY_DELAY);
    }

    setConnection(host: string, port: number) {
        this.disconnect();
        this._host = host;
        this._port = port;
        this.tryConnect();
    }

    private startPolling() {
        this.stopPolling();
        this._pollTimer = setInterval(() => this.pollState(), POLL_INTERVAL);
        // Immediate first poll
        this.pollState();
    }

    private stopPolling() {
        if (this._pollTimer) {
            clearInterval(this._pollTimer);
            this._pollTimer = null;
        }
    }

    private async pollState() {
        try {
            const state = await this.fetchFullState();
            if (state) {
                this._state = state;
                this._onStateUpdate.fire(state);
            }
        } catch (e) {
            this._lastError = e instanceof Error ? e.message : String(e);
            this.stopPolling();
            this.setStatus('error');
            this._onError.fire(this._lastError);
            // Trigger automatic reconnection
            this.scheduleReconnect();
        }
    }

    // ==========================================================================
    // HTTP Helpers
    // ==========================================================================

    private _lastMutation: MutationResponse | null = null;
    private _lastMutationLocation: string | null = null;
    get lastMutation(): MutationResponse | null { return this._lastMutation; }
    get lastMutationLocation(): string | null { return this._lastMutationLocation; }

    private mutationResponse(value: unknown): MutationResponse | null {
        if (!value || typeof value !== 'object' || !('receipt' in value)) { return null; }
        const carrier = value as MutationResponse;
        if (carrier.related_receipts !== undefined && !Array.isArray(carrier.related_receipts)) {
            throw new Error('Invalid related mutation receipts');
        }
        for (const receipt of [carrier.receipt, ...(carrier.related_receipts || [])]) {
            if (receipt?.schema_version !== 1 || typeof receipt.attempt_id !== 'string'
                || typeof receipt.runtime_epoch !== 'string' || !receipt.state
                || typeof receipt.state.state !== 'string') {
                throw new Error('Invalid mutation receipt response');
            }
        }
        this._lastMutation = carrier;
        return carrier;
    }

    private decodeResponse<T>(value: unknown, path: string, method: string, response: Response): T | null {
        if (path === '/eval') { return value as T; }
        const carrier = this.mutationResponse(value);
        if (!carrier) { return value as T; }
        this._lastMutationLocation = response.headers.get('location');
        const receipts = [carrier.receipt, ...(carrier.related_receipts || [])];
        const failed = receipts.some(receipt => receipt.state.state === 'terminal'
            && receipt.state.details?.outcome !== 'applied');
        const pending = receipts.some(receipt => receipt.state.state !== 'terminal');
        const legacy = carrier.legacy_result;
        const error = legacy && typeof legacy === 'object' && 'error' in legacy;
        if (failed || error || (pending && /^\/(patterns|melodies)(?:\/|$)/.test(path))) {
            const uncertain = pending || receipts.some(receipt => receipt.state.details?.outcome === 'partial');
            throw new MutationResponseError(`HTTP ${response.status}: ${JSON.stringify(value)}${uncertain ? '; queued changes may still apply' : ''}`,
                carrier, response.headers.get('location'), response.status);
        }
        const queuedCreate = method === 'POST' && (path === '/voices' || path === '/samples');
        if (pending && queuedCreate && (!legacy || typeof legacy !== 'object'
            || !('operation' in legacy) || legacy.operation !== (path === '/voices' ? 'create_voice' : 'load_sample')
            || !('id' in legacy) || typeof legacy.id !== 'string'
            || !('pending' in legacy) || legacy.pending !== true || !('state' in legacy) || legacy.state !== 'queued')) {
            throw new MutationResponseError('Invalid queued operation response', carrier,
                response.headers.get('location'), response.status);
        }
        return legacy === undefined ? null : legacy as T;
    }

    private async fetch<T>(
        path: string,
        options: RequestInit = {}
    ): Promise<T | null> {
        const url = `${this.baseUrl}${path}`;

        const controller = new AbortController();
        const isMutation = options.method !== undefined && options.method !== 'GET';
        const timeout = isMutation ? Math.max(this._connectionTimeout, 6000) : this._connectionTimeout;
        const timeoutId = setTimeout(() => controller.abort(), timeout);

        try {
            const response = await fetch(url, {
                ...options,
                signal: controller.signal,
                headers: {
                    'Content-Type': 'application/json',
                    ...options.headers,
                },
            });

            clearTimeout(timeoutId);

            if (!response.ok) {
                if (response.status === 404 && (!options.method || options.method === 'GET')) {
                    return null;
                }
                const detail = await response.text();
                let value: unknown;
                try { value = JSON.parse(detail); } catch { /* Preserve non-JSON HTTP errors. */ }
                const carrier = this.mutationResponse(value);
                if (carrier) {
                    this._lastMutationLocation = response.headers.get('location');
                    throw new MutationResponseError(`HTTP ${response.status}: ${detail || response.statusText}`,
                        carrier, response.headers.get('location'), response.status);
                }
                throw new Error(`HTTP ${response.status}: ${detail || response.statusText}`);
            }

            if (response.status === 204) {
                return null;
            }

            // Check if response has content before parsing JSON
            const contentLength = response.headers.get('content-length');
            const contentType = response.headers.get('content-type');

            // If no content-length or it's 0, or no JSON content-type, return null
            if (contentLength === '0' || contentLength === null) {
                // Try to read body - if empty, return null
                const text = await response.text();
                if (!text || text.trim() === '') {
                    return null;
                }
                // If there is text, try to parse it as JSON
                let value: unknown;
                try { value = JSON.parse(text); } catch { return null; }
                return this.decodeResponse<T>(value, path, options.method || 'GET', response);
            }

            // If content-type isn't JSON, return null
            if (contentType && !contentType.includes('application/json')) {
                return null;
            }

            return this.decodeResponse<T>(await response.json(), path, options.method || 'GET', response);
        } catch (e) {
            clearTimeout(timeoutId);
            if (e instanceof Error && e.name === 'AbortError') {
                throw new Error(isMutation ? 'Connection timeout; queued changes may still apply' : 'Connection timeout');
            }
            throw e;
        }
    }

    private async get<T>(path: string): Promise<T | null> {
        return this.fetch<T>(path);
    }

    private async post<T>(path: string, body?: unknown): Promise<T | null> {
        return this.fetch<T>(path, {
            method: 'POST',
            body: body ? JSON.stringify(body) : undefined,
        });
    }

    private async patch<T>(path: string, body: unknown): Promise<T | null> {
        return this.fetch<T>(path, {
            method: 'PATCH',
            body: JSON.stringify(body),
        });
    }

    private async put<T>(path: string, body: unknown): Promise<T | null> {
        return this.fetch<T>(path, {
            method: 'PUT',
            body: JSON.stringify(body),
        });
    }

    private async delete(path: string): Promise<boolean> {
        try {
            await this.fetch(path, { method: 'DELETE' });
            return true;
        } catch {
            return false;
        }
    }

    // ==========================================================================
    // Full State Fetch
    // ==========================================================================

    async fetchFullState(): Promise<SessionState | null> {
        // Fetch all entities in parallel for efficiency
        const [
            transport,
            groups,
            voices,
            patterns,
            melodies,
            sequences,
            effects,
            samples,
            synthdefs,
            live,
        ] = await Promise.all([
            this.getTransport(),
            this.getGroups(),
            this.getVoices(),
            this.getPatterns(),
            this.getMelodies(),
            this.getSequences(),
            this.getEffects(),
            this.getSamples(),
            this.getSynthDefs(),
            this.getLiveState(),
        ]);

        if (!transport) {
            return null;
        }

        return {
            connected: true,
            transport,
            groups: groups ?? [],
            voices: voices ?? [],
            patterns: patterns ?? [],
            melodies: melodies ?? [],
            sequences: sequences ?? [],
            effects: effects ?? [],
            samples: samples ?? [],
            synthdefs: synthdefs ?? [],
            live: live ?? {
                transport,
                active_synths: [],
                active_sequences: [],
                active_fades: [],
            },
        };
    }

    // ==========================================================================
    // Transport API
    // ==========================================================================

    async getTransport(): Promise<TransportState | null> {
        return this.get<TransportState>('/transport');
    }

    async updateTransport(update: TransportUpdate): Promise<TransportState | null> {
        return this.patch<TransportState>('/transport', update);
    }

    async startTransport(): Promise<TransportState | null> {
        return this.post<TransportState>('/transport/start');
    }

    async stopTransport(): Promise<TransportState | null> {
        return this.post<TransportState>('/transport/stop');
    }

    async seekTransport(beat: number): Promise<TransportState | null> {
        return this.post<TransportState>('/transport/seek', { beat });
    }

    // ==========================================================================
    // Groups API
    // ==========================================================================

    async getGroups(): Promise<Group[] | null> {
        return this.get<Group[]>('/groups');
    }

    async getGroup(path: string): Promise<Group | null> {
        return this.get<Group>(`/groups/${encodeURIComponent(path)}`);
    }

    async updateGroup(path: string, update: GroupUpdate): Promise<Group | null> {
        return this.patch<Group>(`/groups/${encodeURIComponent(path)}`, update);
    }

    async muteGroup(path: string): Promise<Group | null> {
        return this.post<Group>(`/groups/${encodeURIComponent(path)}/mute`);
    }

    async unmuteGroup(path: string): Promise<Group | null> {
        return this.post<Group>(`/groups/${encodeURIComponent(path)}/unmute`);
    }

    async soloGroup(path: string): Promise<Group | null> {
        return this.post<Group>(`/groups/${encodeURIComponent(path)}/solo`);
    }

    async unsoloGroup(path: string): Promise<Group | null> {
        return this.post<Group>(`/groups/${encodeURIComponent(path)}/unsolo`);
    }

    /** Absent/null/zero duration sets immediately; positive duration receives HTTP 422. Use /fades. */
    async setGroupParam(
        path: string,
        param: string,
        value: number,
        fadeBeats?: number | null
    ): Promise<void> {
        if (fadeBeats != null && !Number.isFinite(fadeBeats)) {
            throw new Error('fadeBeats must be finite; no parameter change sent');
        }
        await this.put(`/groups/${encodeURIComponent(path)}/params/${param}`, {
            value,
            fade_beats: fadeBeats,
        });
    }

    // ==========================================================================
    // Voices API
    // ==========================================================================

    async getVoices(): Promise<Voice[] | null> {
        return this.get<Voice[]>('/voices');
    }

    async getVoice(name: string): Promise<Voice | null> {
        return this.get<Voice>(`/voices/${encodeURIComponent(name)}`);
    }

    async updateVoice(name: string, update: VoiceUpdate): Promise<Voice | null> {
        return this.patch<Voice>(`/voices/${encodeURIComponent(name)}`, update);
    }

    async triggerVoice(name: string, params?: Record<string, number>): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/trigger`, { params });
    }

    async stopVoice(name: string): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/stop`);
    }

    async noteOn(name: string, note: number, velocity = 100): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/note-on`, { note, velocity });
    }

    async noteOff(name: string, note: number): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/note-off`, { note });
    }

    async muteVoice(name: string): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/mute`);
    }

    async unmuteVoice(name: string): Promise<void> {
        await this.post(`/voices/${encodeURIComponent(name)}/unmute`);
    }

    /** Absent/null/zero duration sets immediately; positive duration receives HTTP 422. Use /fades. */
    async setVoiceParam(
        name: string,
        param: string,
        value: number,
        fadeBeats?: number | null
    ): Promise<void> {
        if (fadeBeats != null && !Number.isFinite(fadeBeats)) {
            throw new Error('fadeBeats must be finite; no parameter change sent');
        }
        await this.put(`/voices/${encodeURIComponent(name)}/params/${param}`, {
            value,
            fade_beats: fadeBeats,
        });
    }

    // ==========================================================================
    // Patterns API
    // ==========================================================================

    async getPatterns(): Promise<Pattern[] | null> {
        return this.get<Pattern[]>('/patterns');
    }

    async getPattern(name: string): Promise<Pattern | null> {
        return this.get<Pattern>(`/patterns/${encodeURIComponent(name)}`);
    }

    async updatePattern(name: string, update: PatternUpdate): Promise<Pattern | null> {
        console.log(`[RuntimeManager] PATCH /patterns/${name}:`, JSON.stringify(update));
        const result = await this.patch<Pattern>(`/patterns/${encodeURIComponent(name)}`, update);
        console.log(`[RuntimeManager] Response:`, result ? JSON.stringify(result) : 'null');
        return result;
    }

    async startPattern(name: string, quantizeBeats?: number): Promise<Pattern | null> {
        return this.post<Pattern>(`/patterns/${encodeURIComponent(name)}/start`, {
            quantize_beats: quantizeBeats,
        });
    }

    async stopPattern(name: string, quantizeBeats?: number): Promise<Pattern | null> {
        return this.post<Pattern>(`/patterns/${encodeURIComponent(name)}/stop`, {
            quantize_beats: quantizeBeats,
        });
    }

    // ==========================================================================
    // Melodies API
    // ==========================================================================

    async getMelodies(): Promise<Melody[] | null> {
        return this.get<Melody[]>('/melodies');
    }

    async getMelody(name: string): Promise<Melody | null> {
        return this.get<Melody>(`/melodies/${encodeURIComponent(name)}`);
    }

    async updateMelody(name: string, update: MelodyUpdate): Promise<Melody | null> {
        return this.patch<Melody>(`/melodies/${encodeURIComponent(name)}`, update);
    }

    async startMelody(name: string, quantizeBeats?: number): Promise<Melody | null> {
        return this.post<Melody>(`/melodies/${encodeURIComponent(name)}/start`, {
            quantize_beats: quantizeBeats,
        });
    }

    async stopMelody(name: string, quantizeBeats?: number): Promise<Melody | null> {
        return this.post<Melody>(`/melodies/${encodeURIComponent(name)}/stop`, {
            quantize_beats: quantizeBeats,
        });
    }

    // ==========================================================================
    // Sequences API
    // ==========================================================================

    async getSequences(): Promise<Sequence[] | null> {
        return this.get<Sequence[]>('/sequences');
    }

    async getSequence(name: string): Promise<Sequence | null> {
        return this.get<Sequence>(`/sequences/${encodeURIComponent(name)}`);
    }

    async updateSequence(name: string, update: SequenceUpdate): Promise<Sequence | null> {
        return this.patch<Sequence>(`/sequences/${encodeURIComponent(name)}`, update);
    }

    async startSequence(name: string, playOnce = false): Promise<void> {
        await this.post(`/sequences/${encodeURIComponent(name)}/start`, { play_once: playOnce });
    }

    async stopSequence(name: string): Promise<void> {
        await this.post(`/sequences/${encodeURIComponent(name)}/stop`);
    }

    async pauseSequence(name: string): Promise<void> {
        await this.post(`/sequences/${encodeURIComponent(name)}/pause`);
    }

    // ==========================================================================
    // Effects API
    // ==========================================================================

    async getEffects(): Promise<Effect[] | null> {
        return this.get<Effect[]>('/effects');
    }

    async getEffect(id: string): Promise<Effect | null> {
        return this.get<Effect>(`/effects/${encodeURIComponent(id)}`);
    }

    async updateEffect(id: string, update: EffectUpdate): Promise<Effect | null> {
        return this.patch<Effect>(`/effects/${encodeURIComponent(id)}`, update);
    }

    async removeEffect(id: string): Promise<boolean> {
        return this.delete(`/effects/${encodeURIComponent(id)}`);
    }

    /** Absent/null/zero duration sets immediately; positive duration receives HTTP 422. Use /fades. */
    async setEffectParam(
        id: string,
        param: string,
        value: number,
        fadeBeats?: number | null
    ): Promise<void> {
        if (fadeBeats != null && !Number.isFinite(fadeBeats)) {
            throw new Error('fadeBeats must be finite; no parameter change sent');
        }
        await this.put(`/effects/${encodeURIComponent(id)}/params/${param}`, {
            value,
            fade_beats: fadeBeats,
        });
    }

    // ==========================================================================
    // Samples API
    // ==========================================================================

    async getSamples(): Promise<Sample[] | null> {
        return this.get<Sample[]>('/samples');
    }

    async getSample(id: string): Promise<Sample | null> {
        return this.get<Sample>(`/samples/${encodeURIComponent(id)}`);
    }

    async loadSample(path: string, id?: string): Promise<QueuedOperation | null> {
        return this.post<QueuedOperation>('/samples', { id, path });
    }

    async deleteSample(id: string): Promise<boolean> {
        return this.delete(`/samples/${encodeURIComponent(id)}`);
    }

    // ==========================================================================
    // SynthDefs API
    // ==========================================================================

    async getSynthDefs(): Promise<SynthDef[] | null> {
        return this.get<SynthDef[]>('/synthdefs');
    }

    async getSynthDef(name: string): Promise<SynthDef | null> {
        return this.get<SynthDef>(`/synthdefs/${encodeURIComponent(name)}`);
    }

    // ==========================================================================
    // Fades API
    // ==========================================================================

    async getFades(): Promise<ActiveFade[] | null> {
        return this.get<ActiveFade[]>('/fades');
    }

    // ==========================================================================
    // Live State API
    // ==========================================================================

    async getLiveState(): Promise<LiveState | null> {
        return this.get<LiveState>('/live');
    }

    async getMeters(): Promise<MeterLevels | null> {
        return this.get<MeterLevels>('/live/meters');
    }

    // ==========================================================================
    // Eval API
    // ==========================================================================

    async evalCode(code: string): Promise<{ success: boolean; result?: string; error?: string }> {
        const result = await this.post<{ success: boolean; result?: string; error?: string }>('/eval', { code });
        return result ?? { success: false, error: 'No response from server' };
    }

    // ==========================================================================
    // Voice Management
    // ==========================================================================

    async createVoice(voice: VoiceCreate): Promise<QueuedOperation | null> {
        return this.post<QueuedOperation>('/voices', voice);
    }

    /** Wait for readable core publication before dependent commands, without a backend receipt. */
    async waitForVoice(id: string, timeoutMs = 6000): Promise<Voice> {
        const deadline = Date.now() + timeoutMs;
        do {
            const voice = await this.getVoice(id);
            if (voice) return voice;
            if (Date.now() >= deadline) break;
            await this.sleep(20);
        } while (Date.now() < deadline);
        throw new Error(`Voice ${id} is still unavailable; queued creation may still apply or may have failed`);
    }

    async deleteVoice(name: string): Promise<boolean> {
        return this.delete(`/voices/${encodeURIComponent(name)}`);
    }

    // ==========================================================================
    // Cleanup
    // ==========================================================================

    dispose() {
        this.stopPolling();
        this.cancelReconnect();
        this._onStatusChange.dispose();
        this._onStateUpdate.dispose();
        this._onError.dispose();
    }
}
