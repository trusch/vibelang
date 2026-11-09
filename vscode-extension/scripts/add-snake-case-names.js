#!/usr/bin/env node
/**
 * Synchronize packaged UGen JSON from independently authenticated DSP source.
 * Callable names and rates remain owned by the canonical DSP manifests.
 */

const fs = require('fs');
const path = require('path');

/**
 * Convert PascalCase/CamelCase to snake_case
 * Handles acronyms properly: HPF -> hpf, LFSaw -> lf_saw, SinOsc -> sin_osc
 */
function toSnakeCase(str) {
    let result = '';
    for (let i = 0; i < str.length; i++) {
        const char = str[i];
        const isUpper = char >= 'A' && char <= 'Z';
        const nextChar = str[i + 1];
        const nextIsLower = nextChar && nextChar >= 'a' && nextChar <= 'z';
        const prevChar = str[i - 1];
        const prevIsUpper = prevChar && prevChar >= 'A' && prevChar <= 'Z';

        if (isUpper && i > 0 && !prevIsUpper) {
            // New word starting with uppercase after lowercase
            result += '_' + char.toLowerCase();
        } else if (isUpper && prevIsUpper && nextIsLower) {
            // End of acronym (e.g., the 'S' in 'LFSaw')
            result += '_' + char.toLowerCase();
        } else {
            result += char.toLowerCase();
        }
    }
    return result;
}

// Keep one byte-level ownership contract with xtask. The frozen authority is
// independent of either generator's output; never bless an observed catalogue.
const crypto = require('crypto');
const ROOT = path.resolve(__dirname, '../..');
const AUTHORITY = 'api/contract/native-v1-reconciliation.json';
const AUTHORITY_SHA256 = '9eb12e39730d480055809f163f1f953309fefd08bb6fc4fb7b5a985f1b5f72d5';
const CANONICAL = 'crates/vibelang-dsp/ugen_manifests/';
const LSP = 'crates/vibelang-lsp/src/data/ugen_manifests/';
const EDITOR_PATHS = [LSP, 'vscode-extension/ugen_manifests/'];
// Exact 7f5a783 imports, retained in the immutable reviewed source tree.
const LEGACY_VSCODE = {
    "vscode-extension/ugen_manifests/analysis.json": "a69c00b2521484b245c15c0350657ecc9f2c15c75a05c0710153903bbaab9207",
    "vscode-extension/ugen_manifests/buffers.json": "33f9b6b560533dce6a9d9917e3f416837f831001bc24f5c8bf00728582cb402c",
    "vscode-extension/ugen_manifests/control.json": "f2f1d3d298b9a8faaacd1f8c178baf316948dc6077765e9ab939be295f50efb8",
    "vscode-extension/ugen_manifests/conversion.json": "711fade384b03fa8ccdd05a0c631698a3bdff17e394db3e4a14970fd37b75532",
    "vscode-extension/ugen_manifests/delays.json": "14fc109604feeeb358cb9c5929a6a856d5f5a20fd7bef3cd3127f276fbbe2ec5",
    "vscode-extension/ugen_manifests/demand.json": "0849d176b3e59137cafa0316ca3bf20e92b236e38c378cee1a87f9a1914be929",
    "vscode-extension/ugen_manifests/envelopes.json": "bf4474604cbe7d45c867789c4c255e08d002420cfb73a1d07fa83fa502fe2ba2",
    "vscode-extension/ugen_manifests/filters.json": "a990e6f1e6d9ce1d60e3482461e90944c40a5ae550df825351578e98ce866551",
    "vscode-extension/ugen_manifests/info.json": "2bacf18dd2b8f60a1e32dda376d7d5125114281ab08207d97ee2527efaa589eb",
    "vscode-extension/ugen_manifests/inout.json": "ecacebd8bad819332c8ce13b0492a46847b5f9d425612a500ec52b4614b4b7f9",
    "vscode-extension/ugen_manifests/math.json": "63ab67a377961ea5cf77d2ddd59fe1b6e01fcd63f9c86546ee38ca05df36ce7d",
    "vscode-extension/ugen_manifests/multichannel.json": "37517e5f3dc66819f61f5a7bb8ace1921282415f10551d2defa5c3eb0985b570",
    "vscode-extension/ugen_manifests/noise.json": "eb89df0fc787aeb152729d8e396163b313ece34a52718ab79221eb5271a474b9",
    "vscode-extension/ugen_manifests/oscillators.json": "101f7723baebfb3dac83fe225ceb7d982de75b22a806da299897def6d0a233c2",
    "vscode-extension/ugen_manifests/panning.json": "d2dac6c0a18abb0b7551b9d50075196981de92780f9707dba9038b870a34ead6",
    "vscode-extension/ugen_manifests/random.json": "6171c07be1b549a9233df6f6075d48d5e3875b17c1754729a1976f00e92e44c9",
    "vscode-extension/ugen_manifests/triggers.json": "7f73a0c97749e08592ccc7543cfe6ebe98690a5b340c5a1d34993166a70956a3"
};
const sha256 = bytes => crypto.createHash('sha256').update(bytes).digest('hex');

function jsonPaths(root, directory) {
    return fs.readdirSync(path.join(root, directory), { withFileTypes: true }).flatMap(entry => {
        const relative = directory + entry.name;
        if (entry.isDirectory()) return jsonPaths(root, relative + '/');
        if (!relative.endsWith('.json')) return [];
        if (!entry.isFile()) throw new Error(`UGen JSON is not a regular file: ${relative}`);
        return [relative];
    }).sort();
}

function projectionPlan(root, check) {
    const bytes = fs.readFileSync(path.join(root, AUTHORITY));
    if (sha256(bytes) !== AUTHORITY_SHA256) throw new Error('Reviewed UGen authority changed');
    const reviewed = JSON.parse(bytes).source_files;
    const canonical = Object.keys(reviewed).filter(file => file.startsWith(CANONICAL)).sort();
    const bundled = Object.keys(reviewed).filter(file => file.startsWith(LSP)).map(file => file.slice(LSP.length)).sort();
    const samePaths = (actual, expected) => JSON.stringify(actual) === JSON.stringify(expected);
    if (!samePaths(jsonPaths(root, CANONICAL), canonical)) throw new Error('Canonical UGen path set differs');
    for (const file of canonical) {
        if (sha256(fs.readFileSync(path.join(root, file))) !== reviewed[file]) {
            throw new Error(`Canonical UGen source changed: ${file}`);
        }
    }
    const plans = [];
    for (const directory of EDITOR_PATHS) {
        const expected = bundled.map(file => directory + file).sort();
        if (!samePaths(jsonPaths(root, directory), expected)) throw new Error(`UGen projection path set differs: ${directory}`);
        for (const file of bundled) {
            const target = directory + file;
            const generated = fs.readFileSync(path.join(root, CANONICAL + file));
            const existing = fs.readFileSync(path.join(root, target));
            if (!existing.equals(generated) && (check || sha256(existing) !== (reviewed[target] || LEGACY_VSCODE[target]))) {
                throw new Error(`Stale or unauthenticated editor UGen projection: ${target}`);
            }
            plans.push({ target, generated });
        }
    }
    return plans;
}

function syncUGenProjections(root, check) {
    const plans = projectionPlan(root, check);
    if (!check) {
        for (const { target, generated } of plans) fs.writeFileSync(path.join(root, target), generated);
    }
}

function refreshCatalogue(editorPath, file, check) {
    const target = path.relative(ROOT, path.join(editorPath, file)).split(path.sep).join('/');
    const plan = projectionPlan(ROOT, check).find(plan => plan.target === target);
    if (!plan) throw new Error(`Unowned UGen projection: ${target}`);
    if (!check) fs.writeFileSync(path.join(ROOT, target), plan.generated);
}

function main() {
    const check = process.argv.includes('--check');
    syncUGenProjections(ROOT, check);
    console.log('Both complete editor UGen catalogues match canonical DSP bytes');
}

module.exports = { toSnakeCase, refreshCatalogue, syncUGenProjections };
if (require.main === module) main();
