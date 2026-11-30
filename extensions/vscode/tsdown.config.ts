import { defineConfig } from 'tsdown';

export default defineConfig([
	{
		entry: ['src/extension.ts'],
		outDir: 'out',
		format: 'es',
		platform: 'node',
		target: 'node24',
		sourcemap: false,
		clean: true,
		minify: 'dce-only',
		deps: { neverBundle: ['vscode', 'node:url', 'node:fs'] },
	},
	{
		entry: ['src/web/extension.ts'],
		outDir: 'dist/web',
		format: 'es',
		platform: 'browser',
		target: 'es2022',
		sourcemap: false,
		clean: true,
		minify: 'dce-only',
		deps: { neverBundle: ['vscode', 'node:url', 'node:fs'] },
	},
]);
