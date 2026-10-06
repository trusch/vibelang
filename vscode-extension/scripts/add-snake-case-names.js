#!/usr/bin/env node
/**
 * Script to add snake_case function names to UGen manifest JSON files
 *
 * This script reads each UGen manifest and adds a "functions" array containing
 * the snake_case function names (with _ar and _kr suffixes) that can be used
 * to invoke the UGen in VibeLang code.
 */

const fs = require('fs');
const path = require('path');

// Path to UGen manifests directory
const MANIFESTS_PATH = path.resolve(__dirname, '../../crates/vibelang-dsp/ugen_manifests');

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

// Keep the existing editor coverage: a DSP manifest is inventory, not a host-support claim.
const EDITOR_PATHS = [
    path.resolve(__dirname, '../ugen_manifests'),
    path.resolve(__dirname, '../../crates/vibelang-lsp/src/data/ugen_manifests')
];

function refreshCatalogue(editorPath, file, check) {
    const target = path.join(editorPath, file);
    const existing = JSON.parse(fs.readFileSync(target, 'utf8'));
    const source = fs.readdirSync(MANIFESTS_PATH).filter(file => file.endsWith('.json')).sort()
        .flatMap(file => JSON.parse(fs.readFileSync(path.join(MANIFESTS_PATH, file), 'utf8')));
    const definitions = new Map(source.map(ugen => [ugen.name, ugen]));
    const output = existing.flatMap(entry => {
        const definition = definitions.get(entry.name);
        if (!definition) {
            if (check) throw new Error(`No DSP definition for ${entry.name} in ${file}`);
            return [];
        }
        if (definition.pseudo || definition.unavailable_reason || definition.requires_plugin) return [];
        const rates = (definition.rates || []).filter(rate => ['ar', 'kr', 'ir'].includes(rate));
        if (!rates.length) return [];
        return [{ ...definition, rates, functions: rates.map(rate => `${toSnakeCase(definition.name)}_${rate}`) }];
    });
    const serialized = JSON.stringify(output, null, 2) + '\n';
    if (check) {
        if (fs.readFileSync(target, 'utf8') !== serialized) throw new Error(`Stale editor manifest: ${target}`);
    } else fs.writeFileSync(target, serialized);
}

function main() {
    const check = process.argv.includes('--check');
    for (const editorPath of EDITOR_PATHS) {
        for (const file of fs.readdirSync(editorPath).filter(file => file.endsWith('.json')).sort()) {
            refreshCatalogue(editorPath, file, check);
        }
    }
    console.log(check ? 'Editor UGen catalogues match DSP source' : 'Refreshed editor UGen catalogues from DSP source');
}

module.exports = { toSnakeCase, refreshCatalogue };
if (require.main === module) main();
