#!/usr/bin/env node
/**
 * Script to generate stdlib metadata JSON from .vibe files
 *
 * This parses the stdlib directory and extracts synthdef definitions,
 * including names, parameters, and descriptions.
 */

const fs = require('fs');
const path = require('path');

// Path to stdlib directory (relative to vscode-extension)
const STDLIB_PATH = path.resolve(__dirname, '../../crates/vibelang-std/stdlib');
const OUTPUT_PATH = path.resolve(__dirname, '../src/data/stdlib.json');

/**
 * Recursively find all .vibe files in a directory
 */
function findVibeFiles(dir, files = []) {
    const entries = fs.readdirSync(dir, { withFileTypes: true });

    for (const entry of entries) {
        const fullPath = path.join(dir, entry.name);
        if (entry.isDirectory()) {
            findVibeFiles(fullPath, files);
        } else if (entry.name.endsWith('.vibe')) {
            files.push(fullPath);
        }
    }

    return files;
}

/**
 * Parse a .vibe file and extract synthdef and effect definitions
 */
function parseVibeFile(filePath) {
    const content = fs.readFileSync(filePath, 'utf-8');
    const synthdefs = [];

    // Extract description from first line comment
    const descriptionMatch = content.match(/^\/\/\s*(.+)$/m);
    const fileDescription = descriptionMatch ? descriptionMatch[1].trim() : null;

    // Calculate relative path from stdlib root
    const relativePath = path.relative(STDLIB_PATH, filePath).replace(/\\/g, '/');
    const importPath = `stdlib/${relativePath}`;

    // Determine category from path
    const pathParts = relativePath.split('/');
    const category = pathParts[0]; // e.g., "bass", "leads", "drums", "effects"
    const subcategory = pathParts.length > 2 ? pathParts[1] : null;

    for (const definition of parseDefinitions(content)) {
        synthdefs.push({
            name: definition.name,
            type: definition.kind === 'define_fx' ? 'effect' : 'instrument',
            description: fileDescription,
            category, subcategory, importPath, sourcePath: relativePath,
            params: definition.params,
            ...(relativePath.startsWith('processors/loopers/') ? { availability: 'native' } : {})
        });
    }

    return synthdefs;
}

// Strip comments while preserving string literals, including paths containing //.
function withoutComments(code) {
    return code.replace(/"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|\/\/[^\n]*|\/\*[\s\S]*?\*\//g,
        token => token.startsWith('//') || token.startsWith('/*') ? token.replace(/[^\n]/g, ' ') : token);
}

function definitionEnd(code, start) {
    let depth = 0;
    let quote = null;
    for (let i = start; i < code.length; i++) {
        const ch = code[i];
        if (quote) {
            if (ch === '\\') i++;
            else if (ch === quote) quote = null;
        } else if (ch === '"' || ch === "'") quote = ch;
        else if ('([{'.includes(ch)) depth++;
        else if (')]}'.includes(ch)) depth--;
        else if (ch === ';' && depth === 0) return i + 1;
    }
    return code.length;
}

function parseDefinitions(content) {
    const code = withoutComments(content);
    const definitions = [];
    const calls = /\b(define_synthdef|define_fx)\s*\(\s*"([^"]+)"/g;
    let match;
    while ((match = calls.exec(code))) {
        const tail = code.slice(calls.lastIndex);
        // A definition's parameters precede its DSP body in both builder and chain forms.
        const bodyStart = tail.search(/\.body(?:_map)?\s*\(/);
        if (bodyStart < 0) throw new Error(`Missing body for ${match[2]}`);
        const nextDefinition = tail.search(/\bdefine_(?:synthdef|fx)\s*\(/);
        if (nextDefinition >= 0 && nextDefinition < bodyStart) throw new Error(`Missing body for ${match[2]}`);
        const end = definitionEnd(code, match.index);
        definitions.push({ kind: match[1], name: match[2], params: extractParams(tail.slice(0, bodyStart)),
            start: match.index, source: content.slice(match.index, end) });
    }
    return definitions;
}

function extractParams(code) {
    return [...code.matchAll(/\.param\s*\(\s*"([^"]+)"\s*,\s*([^\)]+)\)/g)].map(match => {
        const value = match[2].trim();
        const numeric = Number(value);
        return { name: match[1], default: Number.isFinite(numeric) ? numeric : value };
    });
}

function generateCatalogue() {
    const synthdefs = findVibeFiles(STDLIB_PATH).sort().flatMap(parseVibeFile);
    synthdefs.sort((a, b) => a.category.localeCompare(b.category)
        || (a.subcategory || '').localeCompare(b.subcategory || '') || a.name.localeCompare(b.name));
    return { version: 'source-v1', synthdefs, categories: [...new Set(synthdefs.map(s => s.category))].sort() };
}

function main() {
    const output = JSON.stringify(generateCatalogue(), null, 2) + '\n';
    if (process.argv.includes('--check')) {
        if (fs.readFileSync(OUTPUT_PATH, 'utf8') !== output) throw new Error('Stale stdlib catalogue; run generate-stdlib-metadata.js');
        console.log('Stdlib catalogue matches source');
    } else {
        fs.writeFileSync(OUTPUT_PATH, output);
        console.log(`Written to: ${OUTPUT_PATH}`);
    }
}

module.exports = { parseDefinitions, parseVibeFile, generateCatalogue, withoutComments };
if (require.main === module) main();
