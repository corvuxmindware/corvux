import { defineConfig } from "vitest/config";
import solid from "vite-plugin-solid";

/**
 * Vitest config — runs pure-logic unit tests on the SolidJS / TS code.
 *
 * Why happy-dom: lighter than jsdom, fast enough for our store + helper
 * tests. We don't render full SolidJS components here; component
 * interaction tests live in the Playwright suite.
 *
 * What's in scope: chat store (sessions, memory hooks, switch), search
 * store (mode, hybrid filter), settings store (profile setter), pure
 * helpers (truncate, fuzzy date, RRF math if exposed).
 *
 * What's NOT in scope: SolidJS component rendering, Tauri IPC behavior
 * — Playwright handles those via the browser-mock invoke layer.
 */
/**
 * Newer Node (seen on 26) turns on its own Web Storage global by default.
 * Without `--localstorage-file` that global is `undefined`, and it shadows
 * happy-dom's `localStorage`: 10 tests failed with "Cannot read properties
 * of undefined (reading 'clear')". Turn it off in the test workers, but only
 * where this Node accepts the flag (older versions would refuse to start).
 */
const NODE_WEBSTORAGE_OFF = process.allowedNodeEnvironmentFlags.has("--no-experimental-webstorage")
  ? ["--no-experimental-webstorage"]
  : [];

export default defineConfig({
  // `hot: false` disables solid-refresh instrumentation, which crashes
  // under vitest 4's module evaluator (createRequire trips over the
  // virtual `file:///@solid-refresh` URL).
  plugins: [solid({ hot: false })],
  test: {
    globals: true,
    environment: "happy-dom",
    include: ["tests/unit/**/*.test.ts", "tests/unit/**/*.test.tsx"],
    setupFiles: ["tests/unit/setup.ts"],
    execArgv: NODE_WEBSTORAGE_OFF,
    // Run vitest serially per file — our stores share createRoot scopes
    // and parallel tests would step on each other's signal state.
    fileParallelism: false,
  },
  resolve: {
    alias: {
      "@": "/src",
    },
  },
});
