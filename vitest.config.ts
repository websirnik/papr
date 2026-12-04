import { defineConfig } from "vitest/config";

// Vitest covers the dependency-free, pure logic modules: the browser-extension
// feed detection (feature F6) and the highlight re-anchoring algorithm
// (feature F7, `src/lib/anchor.ts`). Both run in a plain node environment.
// Component tests (`src/components/*.test.tsx`) are limited to presentational
// components rendered to static markup with `react-dom/server` — anything
// needing a live DOM, Tauri or React Query stays out.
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
