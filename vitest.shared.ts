// Coverage options and test limits shared by every first-party test surface. A factory rather
// than one root config with `projects`, because Vitest 4 reads `coverage` only at the root once
// projects exist, which would lose per-package numbers. Each package calls it from its own config.

import type { TestUserConfig } from "vitest/config";

type CoverageOptions = NonNullable<TestUserConfig["coverage"]>;

/**
 * Export conditions that resolve workspace imports to TypeScript source rather than a stale
 * `dist/`. A Vite condition list replaces the defaults, so `import` and `default` are repeated.
 */
export const WORKSPACE_SOURCE_CONDITIONS: string[] = ["@ai-sidekicks/source", "import", "default"];

/** Test material, declarations, build outputs and installed dependencies. */
const SHARED_COVERAGE_EXCLUDES: readonly string[] = [
  "**/__tests__/**",
  "**/*.test.{ts,tsx}",
  "**/*.test-d.ts",
  "**/*.d.ts",
  "**/dist/**",
  "**/out/**",
  "**/node_modules/**",
];

type TestTimeouts = Pick<TestUserConfig, "testTimeout" | "hookTimeout">;

/** Allow extra time for instrumented mutation runs. Stryker still bounds each mutant. */
export function sharedTestTimeouts(): TestTimeouts {
  return process.env["STRYKER_MUTATOR_WORKER"] === undefined
    ? {}
    : { testTimeout: 300_000, hookTimeout: 300_000 };
}

/**
 * The v8 coverage options every package uses. `include` is explicit because Vitest 4 otherwise
 * measures only files a test imported, which hides untested files.
 */
export function sharedCoverageOptions(
  include: readonly string[] = ["src/**/*.{ts,tsx}"],
): CoverageOptions {
  return {
    provider: "v8",
    include: [...include],
    exclude: [...SHARED_COVERAGE_EXCLUDES],
    // `json-summary` feeds CI's per-package table; `json` and `lcov` are the kept reports.
    reporter: ["text-summary", "json-summary", "json", "lcov"],
    reportsDirectory: "./coverage",
    // A failing suite still writes a report.
    reportOnFailure: true,
    clean: true,
  };
}
