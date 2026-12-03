// Owns the native display before an Electron test worker is started and until its project settles.

import { spawn, spawnSync, type ChildProcess } from "node:child_process";
import { randomBytes, randomInt } from "node:crypto";
import {
  closeSync,
  mkdtempSync,
  mkdirSync,
  openSync,
  readFileSync,
  rmSync,
  statSync,
} from "node:fs";
import path from "node:path";
import process from "node:process";
import { setTimeout as pause } from "node:timers/promises";

import type { TestProject } from "vitest/node";

import {
  assertNoX11SocketFallback,
  assertPrivateX11Display,
  privateX11Environment,
  withoutHostDesktop,
  type PrivateX11Display,
} from "#test/helpers/display/environment.ts";

const READINESS_MS = 15_000;
const READINESS_POLL_MS = 25;
const TERMINATION_MS = 2_000;

/** Starts the Electron project's display or refuses a native run on an ordinary desktop. */
export async function setup(project: TestProject): Promise<(() => Promise<void>) | undefined> {
  if (process.platform !== "linux") {
    const mayShowWindows =
      process.platform === "darwin" &&
      process.env["SIDEKICKS_SHOWN_WINDOWS"] === "1" &&
      process.env["GITHUB_ACTIONS"] === "true" &&
      process.env["RUNNER_ENVIRONMENT"] === "github-hosted" &&
      process.env["GITHUB_JOB"] === "desktop-macos";
    if (!mayShowWindows) {
      throw new Error(
        "Electron tests require a private Linux display or the dedicated hosted macOS job. " +
          "The renderer, browser and main-unit projects run without Electron.",
      );
    }
    project.provide("electronTestDisplay", { kind: "native" });
    return;
  }

  const display = new X11Session();
  try {
    project.provide(
      "electronTestDisplay",
      await display.start(project.name === "e2e" || project.name === "endurance"),
    );
    return async () => await display.close();
  } catch (error: unknown) {
    await display.close();
    throw error;
  }
}

class X11Session {
  // Openbox receives a shell command for its readiness callback. The fixed prefix and mkdtemp
  // suffix form a path with no shell metacharacters.
  readonly #directory = mkdtempSync("/tmp/sidekicks-electron-display-");
  readonly #children: DisplayProcess[] = [];
  readonly #signals = new Map<"SIGINT" | "SIGTERM", () => void>();
  readonly #emergencyClose = (): void => {
    for (const child of this.#children.toReversed()) {
      child.kill("SIGKILL");
    }
    rmSync(this.#directory, { recursive: true, force: true });
  };

  constructor() {
    process.once("exit", this.#emergencyClose);
    for (const signal of ["SIGINT", "SIGTERM"] as const) {
      const handle = (): void => {
        this.#emergencyClose();
        if (process.listenerCount(signal) === 0) {
          process.kill(process.pid, signal);
        }
      };
      this.#signals.set(signal, handle);
      process.prependOnceListener(signal, handle);
    }
  }

  async start(needsWindowManager: boolean): Promise<PrivateX11Display> {
    const environment = withoutHostDesktop(process.env);
    const runtimeDirectory = path.join(this.#directory, "runtime");
    mkdirSync(runtimeDirectory, { mode: 0o700 });
    const authority = path.join(this.#directory, "Xauthority");
    const cookie = randomBytes(16).toString("hex");
    // Xvfb loads this cookie before any client connects. The file is inside the private directory.
    const protocol = Buffer.from("MIT-MAGIC-COOKIE-1").toString("hex");
    const xauth = spawnSync("xauth", ["-q", "-f", authority, "nmerge", "-"], {
      env: environment,
      input: `ffff 0000 0000 0012 ${protocol} 0010 ${cookie}\n`,
      encoding: "utf8",
      timeout: READINESS_MS,
    });
    if (xauth.error !== undefined || xauth.status !== 0) {
      throw new Error(
        "Cannot prepare X11 authentication for Electron tests. Install xauth and retry.",
        { cause: xauth.error ?? new Error(`xauth exited with status ${String(xauth.status)}`) },
      );
    }
    // WSLg mounts the filesystem X11 directory read-only. The Linux abstract socket
    // needs no file there. Keep away from the desktop's usual addresses even before checking.
    const number = String(randomInt(1024, 32768));
    const address = `:${number}`;
    assertNoX11SocketFallback(address);
    const displayNumberFile = path.join(this.#directory, "number");
    const displayNumber = openSync(displayNumberFile, "wx", 0o600);
    let server: DisplayProcess;
    try {
      server = this.#launch(
        "Xvfb",
        [
          address,
          "-displayfd",
          "3",
          "-screen",
          "0",
          "1280x1024x24",
          "-nolisten",
          "tcp",
          "-nolisten",
          "unix",
          "-auth",
          authority,
          "-noreset",
        ],
        environment,
        displayNumber,
      );
    } finally {
      closeSync(displayNumber);
    }
    await server.ready(() => readFileSync(displayNumberFile, "utf8") === `${number}\n`);
    const serverPid = server.pid();
    const display: PrivateX11Display = {
      kind: "x11",
      address,
      authority,
      runtimeDirectory,
      serverPid,
      serverInode: statSync(`/proc/${String(serverPid)}`).ino,
    };
    assertPrivateX11Display(display);

    if (!needsWindowManager) {
      return display;
    }
    const readyFile = path.join(this.#directory, "openbox-ready");
    const windowManager = this.#launch(
      "openbox",
      ["--sm-disable", "--startup", `touch ${readyFile}`],
      {
        ...privateX11Environment(environment, display),
        XDG_CONFIG_HOME: runtimeDirectory,
        XDG_CACHE_HOME: runtimeDirectory,
        XDG_DATA_HOME: runtimeDirectory,
      },
    );
    await windowManager.ready(
      () => statSync(readyFile, { throwIfNoEntry: false }) !== undefined,
      server,
    );
    return { ...display, windowManagerPid: windowManager.pid() };
  }

  async close(): Promise<void> {
    try {
      for (const child of this.#children.toReversed()) {
        await child.close();
      }
    } finally {
      this.#emergencyClose();
      process.off("exit", this.#emergencyClose);
      for (const [signal, handle] of this.#signals) {
        process.off(signal, handle);
      }
    }
  }

  #launch(
    command: string,
    args: string[],
    env: NodeJS.ProcessEnv,
    readinessFd?: number,
  ): DisplayProcess {
    const child = new DisplayProcess(
      command,
      spawn(
        "setpriv",
        [
          "--no-new-privs",
          "--pdeathsig",
          "KILL",
          "/bin/sh",
          "-c",
          // Check after setpriv arms the signal in case the coordinator already died.
          '[ "$PPID" = "$1" ] || exit 1; shift; exec "$@"',
          command,
          String(process.pid),
          command,
          ...args,
        ],
        {
          env,
          stdio: ["ignore", "pipe", "pipe", readinessFd ?? "ignore"],
        },
      ),
    );
    this.#children.push(child);
    return child;
  }
}

class DisplayProcess {
  #output = "";
  #error: Error | undefined;
  #closed = false;
  readonly #exit: Promise<void>;

  constructor(
    readonly command: string,
    readonly child: ChildProcess,
  ) {
    const capture = (text: string): void => {
      this.#output = (this.#output + text).slice(-8_192);
    };
    child.stdout?.setEncoding("utf8").on("data", capture);
    child.stderr?.setEncoding("utf8").on("data", capture);
    child.once("error", (error) => {
      this.#error = error;
    });
    this.#exit = new Promise((resolve) => {
      child.once("exit", () => {
        // A startup helper may still hold its parent's output pipes.
        child.stdout?.destroy();
        child.stderr?.destroy();
      });
      child.once("close", () => {
        this.#closed = true;
        resolve();
      });
    });
  }

  pid(): number {
    this.#ensureRunning();
    // A missing pid is a spawn error; the readiness loop sees the error before calling this.
    return this.child.pid!;
  }

  async ready(isReady: () => boolean, display?: DisplayProcess): Promise<void> {
    const deadline = performance.now() + READINESS_MS;
    while (performance.now() < deadline) {
      this.#ensureRunning();
      if (display !== undefined) {
        display.#ensureRunning();
      }
      if (isReady()) {
        return;
      }
      await pause(READINESS_POLL_MS);
    }
    throw this.#failure("did not become ready within 15 seconds");
  }

  async close(): Promise<void> {
    this.kill("SIGTERM");
    const escalation = setTimeout(() => this.kill("SIGKILL"), TERMINATION_MS);
    try {
      await this.#exit;
    } finally {
      clearTimeout(escalation);
    }
  }

  kill(signal: NodeJS.Signals): void {
    if (!this.#closed && this.child.exitCode === null && this.child.signalCode === null) {
      this.child.kill(signal);
    }
  }

  #ensureRunning(): void {
    if (
      this.#error !== undefined ||
      this.#closed ||
      this.child.exitCode !== null ||
      this.child.signalCode !== null
    ) {
      const outcome =
        this.child.signalCode ?? (this.child.exitCode === null ? undefined : this.child.exitCode);
      throw this.#failure(
        outcome === undefined
          ? "could not start"
          : `stopped before it was ready (${String(outcome)})`,
      );
    }
  }

  #failure(message: string): Error {
    return new Error(
      `The private Electron test display failed: ${this.command} ${message}. ` +
        "Install Xvfb, xauth and util-linux. The e2e and endurance projects also require Openbox." +
        (this.#output.trim() === "" ? "" : `\n${this.#output.trim()}`),
      { cause: this.#error },
    );
  }
}
