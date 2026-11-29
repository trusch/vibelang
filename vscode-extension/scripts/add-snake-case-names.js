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

// The language server embeds a subset of the canonical DSP UGen manifests
// (the include_str! list in ugen_cache.rs). Both editor copies must be exactly
// that subset, byte for byte.
const ROOT = path.resolve(__dirname, '../..');
const CANONICAL = 'crates/vibelang-dsp/ugen_manifests/';
const LSP = 'crates/vibelang-lsp/src/data/ugen_manifests/';
const LSP_CACHE = 'crates/vibelang-lsp/src/data/ugen_cache.rs';
const EDITOR_PATHS = [LSP, 'vscode-extension/ugen_manifests/'];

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
    const cache = fs.readFileSync(path.join(root, LSP_CACHE), 'utf8');
    const bundled = [...cache.matchAll(/include_str!\("ugen_manifests\/([^"]+)"\)/g)].map(match => match[1]).sort();
    if (bundled.length === 0) throw new Error(`No embedded UGen manifests found in ${LSP_CACHE}`);
    const plans = [];
    for (const directory of EDITOR_PATHS) {
        const expected = bundled.map(file => directory + file).sort();
        if (JSON.stringify(jsonPaths(root, directory)) !== JSON.stringify(expected)) {
            throw new Error(`UGen projection path set differs: ${directory}`);
        }
        for (const file of bundled) {
            const target = directory + file;
            const generated = fs.readFileSync(path.join(root, CANONICAL + file));
            if (check && !fs.readFileSync(path.join(root, target)).equals(generated)) {
                throw new Error(`Stale editor UGen projection: ${target}`);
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
