#!/usr/bin/env node
const fs = require('fs');
const path = require('path');
const { withoutComments } = require('./generate-stdlib-metadata');
const root = path.resolve(__dirname, '../..');

function files(dir, suffix) {
    return fs.readdirSync(dir, { withFileTypes: true }).flatMap(entry => {
        const file = path.join(dir, entry.name);
        return entry.isDirectory() ? files(file, suffix) : file.endsWith(suffix) ? [file] : [];
    });
}

function validateApiNames() {
    const source = ['vibelang-rhai', 'vibelang-dsp'].flatMap(crate => files(path.join(root, 'crates', crate, 'src'), '.rs'))
        .map(file => withoutComments(fs.readFileSync(file, 'utf8'))).join('\n');
    const registered = new Set([...source.matchAll(/register_(?:fn|get|set)\s*\(\s*"([^"]+)"/g)].map(match => match[1]));
    const api = JSON.parse(fs.readFileSync(path.join(root, 'vscode-extension/src/data/rhai-api.json'), 'utf8'));
    const browser = fs.readFileSync(path.join(root, 'landing-page/src/data/autocompleteData.js'), 'utf8');
    const lsp = fs.readFileSync(path.join(root, 'crates/vibelang-lsp/src/data/mod.rs'), 'utf8');
    const names = [...api.map(entry => entry.name),
        ...[...browser.matchAll(/name: '([^']+)'/g)].map(match => match[1]),
        ...[...lsp.matchAll(/name: "([^"]+)"/g)].map(match => match[1])];
    for (const name of names) {
        if (!registered.has(name)) throw new Error(`Unregistered API suggestion: ${name}`);
    }
    return names.length;
}

if (require.main === module) console.log(`Source-backed registration names: ${validateApiNames()}`);
module.exports = { validateApiNames };
