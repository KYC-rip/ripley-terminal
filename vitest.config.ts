import { mergeConfig } from 'vite';
import { defineConfig } from 'vitest/config';
import baseConfig from './vite.config';

// tsc -b re-emits compiled .js/.js.map twins next to the .ts sources because
// tsconfig.renderer.json / tsconfig.node.json have no outDir, and vite's default
// resolve.extensions (.mjs, .js, .mts, .ts, .jsx, .tsx, .json) prefers .js —
// so vitest would import stale compiled twins instead of the live .ts sources
// (the false-red round recorded in fact 5163). This TEST-ONLY config keeps the
// production vite.config.ts untouched and puts .ts/.tsx first for resolution.
export default mergeConfig(
  baseConfig,
  defineConfig({
    resolve: {
      extensions: ['.ts', '.tsx', '.mts', '.mjs', '.js', '.jsx', '.json'],
    },
    test: {
      // Only the live TypeScript sources are test files; the compiled .test.js
      // twins emitted by tsc -b must not run (they double the counts and can
      // go stale). Every tracked test in this repo is a .test.ts.
      include: ['src/**/*.test.ts', 'src/**/*.test.tsx'],
    },
  })
);