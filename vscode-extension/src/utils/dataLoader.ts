import * as vscode from 'vscode';
import * as fs from 'fs';
import * as path from 'path';
import { isRuntimeCallableUGen } from './ugenAvailability';

export { isRuntimeCallableUGen } from './ugenAvailability';

export interface UGenInput {
    name: string;
    type: string;
    default: number;
    description: string;
}

export interface UGenDefinition {
    name: string;
    description: string;
    rates: string[];
    inputs: UGenInput[];
    outputs: number;
    category: string;
    pseudo?: boolean;
    unavailable_reason?: string;
    requires_plugin?: string;
    functions?: string[];  // Snake-case function names (e.g., ["hpf_ar", "hpf_kr"])
}

export interface RhaiFunction {
    name: string;
    description: string;
    signature: string;
    example: string;
    insertText?: string;
    receiver?: string | null;
    language_version?: number;
    argument_count?: number;
    return_type?: string;
    parameters?: { name: string | null; accepted_types: string[] }[];
}

export interface StdlibItem {
    name: string;
    description: string;
    category: string;
    subcategory?: string;
    type: 'instrument' | 'effect' | 'utility';
    importPath: string;
    sourcePath?: string;
    availability?: 'native';
    parameters?: { name: string; type: string; default: string; description: string }[];
    params?: { name: string; default?: number | string }[];
    example?: string;
}

export class DataLoader {
    private static _ugens: UGenDefinition[] = [];
    private static _rhaiApi: RhaiFunction[] = [];
    private static _stdlib: StdlibItem[] = [];
    private static _initialized = false;

    private static receiverCode(source: string): string {
        const code = source.split('');
        let quote = '', escaped = false, block = 0, line = false;
        for (let index = 0; index < source.length; index++) {
            const char = source[index], next = source[index + 1];
            if (line) {
                if (char === '\n') { line = false; } else { code[index] = ' '; }
            } else if (block) {
                code[index] = ' ';
                if (char === '/' && next === '*') { block++; code[++index] = ' '; }
                else if (char === '*' && next === '/') { block--; code[++index] = ' '; }
            } else if (quote) {
                code[index] = ' ';
                if (escaped) { escaped = false; }
                else if (char === '\\') { escaped = true; }
                else if (char === quote) { quote = ''; }
            } else if (char === '/' && (next === '/' || next === '*')) {
                line = next === '/'; block = line ? 0 : 1;
                code[index] = code[++index] = ' ';
            } else if ('"\'`'.includes(char)) {
                quote = char; code[index] = '?';
            }
        }
        return code.join('');
    }

    private static receiverStatements(code: string): string[] {
        const statements: string[] = [];
        let nesting = 0, start = 0;
        for (let index = 0; index < code.length; index++) {
            const char = code[index];
            if ('([{'.includes(char)) { nesting++; }
            else if (')]}'.includes(char)) { nesting--; }
            else if (nesting === 0 && (char === ';' || char === '\n')) {
                const statement = code.slice(start, index).trim();
                if (char === '\n' && (/[=.]$/.test(statement) || code.slice(index + 1).trimStart().startsWith('.'))) { continue; }
                if (statement) { statements.push(statement); }
                start = index + 1;
            }
        }
        const statement = code.slice(start).trim();
        if (statement) { statements.push(statement); }
        return statements;
    }

    public static resolveRhaiReceiver(rows: RhaiFunction[], source: string, expression: string): string | undefined {
        const definitions = this.receiverCode(source);
        const resolve = (code: string, depth: number): string | undefined => {
            if (depth > 12) { return undefined; }
            code = (this.receiverStatements(code).pop() ?? '').replace(/^(?:let|const)\s+\w+\s*=\s*/, '');
            let nesting = 0, dot = -1, commas = 0;
            for (let index = 0; index < code.length; index++) {
                const char = code[index];
                if ('([{'.includes(char)) { nesting++; }
                if (')]}'.includes(char)) { nesting--; }
                if (char === '.' && nesting === 0) { dot = index; }
            }
            const receiver = dot < 0 ? undefined : resolve(code.slice(0, dot), depth + 1);
            if (dot >= 0 && !receiver) { return undefined; }
            const call = code.slice(dot + 1).trim().match(/^(\w+)\s*\(([\s\S]*)\)$/);
            if (call) {
                nesting = 0;
                for (const char of call[2]) {
                    if ('([{'.includes(char)) { nesting++; }
                    if (')]}'.includes(char)) { nesting--; }
                    if (char === ',' && nesting === 0) { commas++; }
                }
                const arity = call[2].trim() ? commas + 1 : 0;
                const returns = new Set(rows.filter(row => row.name === call[1] && (row.receiver ?? undefined) === receiver
                    && row.argument_count === arity).map(row => row.return_type));
                return returns.size === 1 ? [...returns][0] : undefined;
            }
            if (!/^\w+$/.test(code)) { return undefined; }
            const matches = [...definitions.matchAll(new RegExp(`\\b(?:let|const)\\s+${code}\\s*=`, 'g'))];
            const definition = matches.pop();
            const value = definition && this.receiverStatements(definitions.slice(definition.index! + definition[0].length))[0];
            return value ? resolve(value, depth + 1) : undefined;
        };
        return resolve(this.receiverCode(expression), 0);
    }

    /**
     * Clear all cached data. Call this when you need to reload data.
     */
    public static clearCache(): void {
        this._ugens = [];
        this._rhaiApi = [];
        this._stdlib = [];
        this._initialized = false;
    }

    public static async loadUGens(extensionPath: string): Promise<UGenDefinition[]> {
        if (this._ugens.length > 0) return this._ugens;

        // Try multiple locations for UGen manifests
        const possiblePaths: string[] = [];

        if (vscode.workspace.workspaceFolders) {
            const rootPath = vscode.workspace.workspaceFolders[0].uri.fsPath;
            // Primary location: crates/vibelang-dsp/ugen_manifests/
            possiblePaths.push(path.join(rootPath, 'crates', 'vibelang-dsp', 'ugen_manifests'));
            // Legacy location at workspace root
            possiblePaths.push(path.join(rootPath, 'ugen_manifests'));
        }

        // Bundled with extension (for production)
        possiblePaths.push(path.join(extensionPath, 'ugen_manifests'));
        possiblePaths.push(path.join(extensionPath, 'out', 'ugen_manifests'));

        let manifestPath = '';
        for (const p of possiblePaths) {
            if (fs.existsSync(p)) {
                manifestPath = p;
                break;
            }
        }

        if (!manifestPath) {
            console.warn(`Vibelang: UGen manifests not found in any of: ${possiblePaths.join(', ')}`);
            return [];
        }

        try {
            const files = fs.readdirSync(manifestPath);
            for (const file of files) {
                if (file.endsWith('.json')) {
                    const content = fs.readFileSync(path.join(manifestPath, file), 'utf-8');
                    const ugens = JSON.parse(content) as UGenDefinition[];
                    this._ugens.push(...ugens.filter(isRuntimeCallableUGen));
                }
            }
        } catch (e) {
            console.error('Error loading UGen manifests:', e);
        }

        return this._ugens;
    }

    public static loadRhaiApi(extensionPath: string, source = ''): RhaiFunction[] {
        let version = 1;
        let executable = false;
        for (const rawLine of source.replace(/^\uFEFF/, '').split(/\r?\n/)) {
            const line = rawLine.trim();
            if (line.startsWith('//') && line.includes('vibe-api')) {
                if (line !== '// vibe-api: 2' || executable || version === 2) { version = 1; break; }
                version = 2;
            } else if (line && !line.startsWith('//')) {
                executable = true;
            }
        }
        return this.loadAllRhaiApi(extensionPath).filter(row => (row.language_version ?? 1) === version);
    }

    private static loadAllRhaiApi(extensionPath: string): RhaiFunction[] {
        if (this._rhaiApi.length > 0) return this._rhaiApi;

        const apiPath = path.join(extensionPath, 'src', 'data', 'rhai-api.json');
        // In production (out folder), the path might differ. 
        // If src/data is not copied to out/, we need to adjust.
        // Typically we bundle it or copy it.
        // Let's check both src location (dev) and out location (prod expectation).
        
        let finalPath = apiPath;
        if (!fs.existsSync(finalPath)) {
            // Try searching relative to the compiled file in 'out'
             // extensionPath/out/data/rhai-api.json?
             finalPath = path.join(extensionPath, 'out', 'data', 'rhai-api.json');
        }
        
        // Actually, in TS compilation, src/data/*.json isn't automatically copied unless configured.
        // We might need to rely on it being in the source tree or copied manually.
        // As a fallback, let's assume it is in root/src/data if we are running from source.
        
        if (fs.existsSync(finalPath)) {
            try {
                const content = fs.readFileSync(finalPath, 'utf-8');
                this._rhaiApi = JSON.parse(content);
            } catch (e) {
                console.error('Error loading Rhai API:', e);
            }
        } else {
             console.warn(`Vibelang: Rhai API not found at ${finalPath}`);
        }

        return this._rhaiApi;
    }

    public static loadStdlib(extensionPath: string): StdlibItem[] {
        if (this._stdlib.length > 0) return this._stdlib;

        // Try multiple locations for stdlib data
        const possiblePaths: string[] = [
            path.join(extensionPath, 'src', 'data', 'stdlib.json'),
            path.join(extensionPath, 'out', 'data', 'stdlib.json'),
        ];

        let finalPath = '';
        for (const p of possiblePaths) {
            if (fs.existsSync(p)) {
                finalPath = p;
                break;
            }
        }

        if (finalPath) {
            try {
                const content = fs.readFileSync(finalPath, 'utf-8');
                const data = JSON.parse(content);
                // Handle both old format (array) and new format ({ synthdefs: [...] })
                if (Array.isArray(data)) {
                    this._stdlib = data;
                } else if (data.synthdefs && Array.isArray(data.synthdefs)) {
                    this._stdlib = data.synthdefs;
                }
            } catch (e) {
                console.error('Error loading stdlib:', e);
            }
        } else {
            console.warn(`Vibelang: Stdlib data not found in: ${possiblePaths.join(', ')}`);
        }

        return this._stdlib;
    }

    /**
     * Get a map of synthdef names to their import paths
     */
    public static getImportMap(extensionPath: string): Map<string, string> {
        const stdlib = this.loadStdlib(extensionPath);
        const map = new Map<string, string>();
        for (const item of stdlib) {
            if (item.importPath) {
                map.set(item.name, item.importPath);
            }
        }
        return map;
    }
}
