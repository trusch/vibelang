// Run only by the Rust independent fixture: every response is recorded from
// create_router -> real Runtime/State/Backend. No HTTP response is manufactured.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const readline = require('node:readline');
const ts = require('typescript');

console.log = console.error = () => {};
const incoming = readline.createInterface({ input: process.stdin })[Symbol.asyncIterator]();
let requests = 0;
async function exchange(message) {
    process.stdout.write(JSON.stringify(message) + '\n');
    const next = await incoming.next();
    assert.equal(next.done, false, 'Rust must return the actual router reply');
    return JSON.parse(next.value);
}
global.fetch = async (url, options = {}) => {
    requests++;
    const reply = await exchange({ kind: 'request', path: new URL(url).pathname,
        method: options.method || 'GET', body: options.body || '',
        media: options.headers?.['Content-Type'] || options.headers?.['content-type'] || null });
    assert.equal(reply.kind, 'response');
    const headers = reply.headers['content-type'] ? reply.headers : {};
    return new Response(reply.body || null, { status: reply.status, headers });
};
const vscode = { EventEmitter: class { event = () => {}; fire() {} dispose() {} } };
const modules = new Map();
function loadSource(file) {
    file = path.resolve(__dirname, '../src', file);
    if (modules.has(file)) return modules.get(file).exports;
    const module = { exports: {} };
    modules.set(file, module);
    const compiled = ts.transpileModule(fs.readFileSync(file, 'utf8'), {
        fileName: file, compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 },
    }).outputText;
    const sourceRequire = name => name === 'vscode' ? vscode : name.startsWith('.')
        ? loadSource(path.resolve(path.dirname(file), name + '.ts')) : require(name);
    new Function('require', 'module', 'exports', compiled)(sourceRequire, module, module.exports);
    return module.exports;
}
const { RuntimeManager } = loadSource('api/runtimeManager.ts');
// Load the actual public type source with the manager; erased unions do not
// provide runtime validators. The real receipts and effects are the oracle.
loadSource('api/types.ts');
const manager = new RuntimeManager({ autoConnect: false });
async function http(method, endpoint, payload) {
    const response = await fetch(manager.baseUrl + endpoint, { method,
        headers: { 'Content-Type': 'application/json' },
        body: payload === undefined ? undefined : JSON.stringify(payload) });
    return { status: response.status, body: await response.text() };
}
function identity(row) { return [row.target_type, row.target_name, row.param_name]; }
function stable(row) {
    assert.equal(typeof row.current_value, 'number');
    assert.ok(Number.isFinite(row.current_value));
    assert.ok(row.progress >= 0 && row.progress <= 1);
    const { current_value, progress, ...receipt } = row;
    return receipt;
}
function owner(rows, family, param) {
    const row = rows.find(row => row.target_type === family && row.param_name === param);
    assert.ok(row, `${family}/${param} must be an actual received owner`);
    assert.equal(row.target_name, '1741');
    return row;
}
async function cancelReceived(row) {
    // RuntimeManager exports no generic fade create/cancel method. Keep the
    // discriminator/reference from its actual received object; translate only
    // the documented DELETE field name param_name -> param.
    return http('DELETE', '/fades', { target_type: row.target_type,
        target_name: row.target_name, param: row.param_name });
}
async function main() {
    const fades = await manager.getFades();
    const live = await manager.getLiveState();
    const alias = await http('GET', '/live/fades');
    assert.equal(alias.status, 200);
    assert.equal(fades.length, 10);
    assert.deepEqual(fades.map(stable), live.active_fades.map(stable));
    assert.deepEqual(fades.map(stable), JSON.parse(alias.body).map(stable));
    assert.deepEqual(fades.map(identity), ['group', 'voice', 'effect', 'pattern', 'melody']
        .flatMap(family => ['color', 'shade'].map(param => [family, '1741', param])));
    let cancelled = 0;
    for (const [family, param, view] of [['pattern', 'color', 'fades'],
        ['melody', 'shade', 'live'], ['group', 'color', 'alias']]) {
        const received = view === 'fades' ? await manager.getFades() : view === 'live'
            ? (await manager.getLiveState()).active_fades : JSON.parse((await http('GET', '/live/fades')).body);
        const row = owner(received, family, param);
        const original = structuredClone(row);
        const queued = await cancelReceived(row);
        assert.equal(queued.status, 202);
        const carrier = JSON.parse(queued.body);
        assert.equal(carrier.receipt.state.state, 'accepted');
        assert.equal(carrier.receipt.request.kind.details.domain, 'fade');
        assert.equal(carrier.receipt.request.kind.details.operation, 'cancel');
        assert.ok(carrier.receipt.attempt_id);
        assert.ok(carrier.receipt.revision);
        assert.equal(carrier.legacy_result, undefined);
        assert.deepEqual(row, original, 'cancel driver leaves the original returned object intact');
        const pending = await manager.getFades();
        assert.ok(pending.some(other => JSON.stringify(identity(other)) === JSON.stringify(identity(row))),
            'queue receipt cannot claim pre-processing removal');
        assert.deepEqual(pending.map(stable), received.map(stable));
        const processed = await exchange({ kind: 'process' });
        assert.deepEqual(processed, { kind: 'processed', count: ++cancelled });
        const after = await manager.getFades();
        assert.equal(after.length, 10 - cancelled);
        assert.ok(!after.some(other => JSON.stringify(identity(other)) === JSON.stringify(identity(row))));
        assert.ok(after.some(other => other.target_type === family && other.param_name !== param),
            'other parameter on the same owner stays active');
        // A syntactically valid object with an absent reference must reach HTTP
        // rejection, never a fabricated local success from the cancel driver.
        const missing = await cancelReceived({ ...row, target_name: 'missing glass owner' });
        assert.equal(missing.status, 404);
        assert.equal(JSON.parse(missing.body).error, 'not_found');
        assert.deepEqual((await manager.getFades()).map(stable), after.map(stable));
    }
    manager.disconnect();
    process.stdout.write(JSON.stringify({ kind: 'done', requests, cancelled }) + '\n');
}
main().then(() => process.exit(0), error => {
    process.stdout.write(JSON.stringify({ kind: 'failure', error: error.stack }) + '\n');
    process.exit(1);
});
