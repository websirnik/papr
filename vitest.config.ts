import { defineConfig } from "vitest/config";

// Vitest covers the dependency-free, pure logic modules: the browser-extension
// feed detection (feature F6) and the highlight re-anchoring algorithm
// (feature F7, `src/lib/anchor.ts`). Both run in a plain node environment.
// Component tests (`src/components/*.test.tsx`) render presentational
// components to static markup with `react-dom/server`; one that needs a live
// DOM opts into jsdom per file (`// @vitest-environment jsdom`, as the
// comments sheet's does) and mocks `../api` — Tauri itself stays out.
// Shared test fixtures live in `src/test/`.
export default defineConfig({
  test: {
    include: [
      "extension/test/**/*.test.{js,ts}",
      "src/lib/**/*.test.ts",
      "src/components/**/*.test.tsx",
    ],
    environment: "node",
  },
});
