// One runtime holds the network proxy for commands with the same policy. The daemon spawns
// each returned argv itself so it records, accounts for, and can stop the entire group.
import { chmodSync } from "node:fs";
import process from "node:process";
import { createInterface } from "node:readline";

import { SandboxManager } from "@anthropic-ai/sandbox-runtime";

// A broker starts with a fresh account environment. Pass the step's private variables and
// input over its pipe, keeping credentials out of the broker's --env command line.
const brokerCommand = [
  "const {argv, environment, input} = await Bun.stdin.json();",
  "const child = Bun.spawn(argv, {",
  "env: {...environment, ...process.env},",
  'stdin: input === null ? "ignore" : Buffer.from(input, "base64"),',
  'stdout: "inherit", stderr: "inherit",',
  "});",
  "process.exitCode = await child.exited;",
].join("\n");

let initialized = false;

async function wrap({ network, workingFolder, temporaryFolder, paths, command, broker, filter }) {
  process.env.CLAUDE_CODE_TMPDIR = temporaryFolder;
  // Every path the service placed is one name, even when it contains
  // pattern characters. Credential denials survive settings-based grants.
  const literal = (path) => ({ path, literal: true });
  const credentials = { files: paths.credentials.map((path) => ({ path, mode: "deny" })) };
  const filesystem = {
    denyRead: paths.denyRead.map(literal),
    allowRead: paths.allowRead.map(literal),
    allowWrite: paths.allowWrite.map(literal),
    denyWrite: [
      "/tmp/claude",
      "/private/tmp/claude",
      "~/.npm/_logs",
      "~/.claude/debug",
      ...paths.denyWrite.map(literal),
    ],
  };
  if (!initialized) {
    if (filter) {
      chmodSync(filter, 0o700);
    }
    await SandboxManager.initialize({
      network,
      credentials: broker ? credentials : undefined,
      filesystem: broker ? filesystem : { allowWrite: [], denyRead: [], denyWrite: [] },
      windows: broker ? { srtWin: { path: broker } } : undefined,
    });
    initialized = true;
  }
  // Only the broker takes a cwd argument. The other backends scan the host's current
  // directory for Git hooks, settings and symlinks while they build the command.
  const previous = process.cwd();
  try {
    if (!broker) {
      process.chdir(workingFolder);
    }
    const { argv } = await SandboxManager.wrapWithSandboxArgv(
      broker ? brokerCommand : command,
      broker ? { exe: process.execPath, args: ["--no-env-file", "--no-install", "-e"] } : undefined,
      broker ? undefined : { filesystem, credentials },
      undefined,
      workingFolder,
    );
    return argv;
  } finally {
    if (!broker) {
      process.chdir(previous);
    }
  }
}

try {
  for await (const line of createInterface({ input: process.stdin })) {
    try {
      const argv = await wrap(JSON.parse(line));
      process.stdout.write(JSON.stringify({ argv }) + "\n");
    } catch (error) {
      process.stdout.write(JSON.stringify({ error: String(error) }) + "\n");
    }
  }
} finally {
  await SandboxManager.reset();
}
