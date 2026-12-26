// A wrong program path fails silently: the start succeeds or fails at once, and the app spends its
// five starts on nothing. So the development path is checked against the checkout's own Cargo
// workspace, and the packaged one against the resources folder the build fills.

import { readFileSync } from "node:fs";
import path from "node:path";

import { expect, it } from "vitest";

import { DAEMON_OPERATING_SYSTEMS } from "#main/operating-system/detached.js";
import { PACKAGE_ROOT } from "#test/helpers/fixture/bundle.js";

import { resolveServiceProgram } from "./program.js";

it("starts the Cargo workspace's development build of the daemon in a checkout", () => {
  const program = resolveServiceProgram(
    {
      isPackaged: false,
      // Where the build writes main's entry, and where every launch, test or not, runs it from.
      mainBundleFolder: path.join(PACKAGE_ROOT, "out", "main"),
      resourcesPath: "/unused-in-a-checkout",
    },
    DAEMON_OPERATING_SYSTEMS.win32,
  );

  expect(program.args).toStrictEqual([]);
  expect(path.basename(program.command)).toBe("sidekicks-daemon.exe");
  const buildFolder = path.dirname(program.command);
  expect(path.basename(buildFolder)).toBe("debug");
  // `target/` sits beside the manifest that declares the Cargo workspace.
  const repositoryRoot = path.dirname(path.dirname(buildFolder));
  expect(readFileSync(path.join(repositoryRoot, "Cargo.toml"), "utf8")).toContain("[workspace]");
  expect(path.basename(path.dirname(buildFolder))).toBe("target");
});

it("starts the daemon in the installed app's resources", () => {
  const program = resolveServiceProgram(
    {
      isPackaged: true,
      mainBundleFolder: "/unused-when-packaged",
      resourcesPath: "/opt/AI Sidekicks/resources",
    },
    DAEMON_OPERATING_SYSTEMS.linux,
  );

  expect(program).toStrictEqual({
    command: path.join("/opt/AI Sidekicks/resources", "service", "bin", "sidekicks-daemon"),
    args: [],
  });
});
