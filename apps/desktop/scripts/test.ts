import { spawnSync } from "node:child_process";
import { createRequire } from "node:module";
import process from "node:process";

const turboEntry = createRequire(import.meta.url).resolve("turbo");
const serialTiers = ["test:browser"];
if (process.platform === "linux") {
  // Each Electron tier builds a different flavor into the same output directory.
  serialTiers.push("test:bundle", "test:smoke", "test:e2e");
} else {
  process.stdout.write(
    "Running the desktop headless tiers. Electron bundle, smoke, and end-to-end tests " +
      "require a private display and run in CI.\n",
  );
}

const batches = [
  ["test:main-unit", "test:renderer"],
  ...serialTiers.map((tier) => [tier, "--concurrency=1"]),
];
const forwarded = process.argv.slice(2);
for (const [index, tasks] of batches.entries()) {
  const finalArguments = index === batches.length - 1 ? forwarded : [];
  const result = spawnSync(
    process.execPath,
    [turboEntry, "run", ...tasks, "--filter=@ai-sidekicks/desktop", ...finalArguments],
    { stdio: "inherit" },
  );
  if (result.error !== undefined) {
    throw new Error(`Turbo could not run ${tasks.join(" ")}.`, { cause: result.error });
  }
  if (result.status !== 0) {
    process.exit(result.status ?? 1);
  }
}
