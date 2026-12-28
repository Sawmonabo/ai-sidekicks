// The verified app answers its CLI on stdout. A second launch hands only its
// intent and a single-use reply name to the instance that owns the profile.
// Nothing here accepts a feed, file path, URL, installation or restart request.
import { randomUUID } from "node:crypto";
import { mkdirSync, readFileSync, rmdirSync, unlinkSync, watch } from "node:fs";
import path from "node:path";
import { app } from "electron";
import {
  APP_UPDATE_CHECK_ARGUMENT,
  APP_UPDATE_STAGE_ARGUMENT,
  type AppUpdateReply,
} from "@ai-sidekicks/contracts/release-manifest";
import * as z from "zod/mini";

import type { MainOperatingSystem } from "../../operating-system/contract.js";
import { readOwnedPath } from "../../operating-system/ownership.js";
import { OWNER_ONLY_FOLDER_MODE, writeOwnerOnlyFile } from "../owner-only-file.js";
import type { AppUpdates } from "./updater.js";

const COMMAND_ACTIONS = ["inspect", "stage"] as const;
type UpdateCommand = {
  action: (typeof COMMAND_ACTIONS)[number];
  id: string;
  program: string;
  version: string;
};
const REQUEST: z.ZodMiniType<UpdateCommand> = z.strictObject({
  action: z.enum(COMMAND_ACTIONS),
  id: z.uuid(),
  program: z.string(),
  version: z.string(),
});
type OpenUpdates = () => Promise<AppUpdates>;
const REPLY = "answer";
const FAILED: AppUpdateReply = { kind: "failed" };
const REPLY_LIMIT = 512;
const COMMAND_LIMIT_MS = 15 * 60 * 1000;

/** A private command invocation has exactly one action and no link or profile overrides. */
export function readUpdateCommand(system: MainOperatingSystem): UpdateCommand | undefined {
  if (!app.isPackaged || !system.loginAgent) return undefined;
  const args = process.argv.slice(1);
  if (args.length !== 1) return undefined;
  const argument = args[0];
  if (argument !== APP_UPDATE_CHECK_ARGUMENT && argument !== APP_UPDATE_STAGE_ARGUMENT)
    return undefined;
  return {
    id: randomUUID(),
    action: argument === APP_UPDATE_CHECK_ARGUMENT ? "inspect" : "stage",
    program: process.execPath,
    version: app.getVersion(),
  };
}

function replyFolder(command: UpdateCommand): string {
  return path.join(app.getPath("userData"), "sidekicks-update-" + command.id);
}

/** Set up the receiver before the other instance can read the command. */
export function takeUpdateCommand(command: UpdateCommand, run: () => void): void {
  const folder = replyFolder(command);
  const file = path.join(folder, REPLY);
  mkdirSync(path.dirname(folder), { recursive: true, mode: OWNER_ONLY_FOLDER_MODE });
  mkdirSync(folder, { mode: OWNER_ONLY_FOLDER_MODE });
  let ended = false;
  const finish = (answer?: string): void => {
    if (ended) return;
    ended = true;
    clearTimeout(deadline);
    watcher.close();
    try {
      if (readOwnedPath(file, "privateFile")) unlinkSync(file);
      rmdirSync(folder);
    } catch {
      console.error("Could not remove the private update reply.");
    }
    if (answer === undefined) run();
    else void printUpdateAnswer(answer, true);
  };
  const watcher = watch(folder, () => {
    if (ended) return;
    try {
      const entry = readOwnedPath(file, "privateFile");
      if (!entry) return;
      // The CLI validates the bounded reply against the Rust contract.
      finish(
        entry.size <= BigInt(REPLY_LIMIT) ? readFileSync(file, "utf8") : JSON.stringify(FAILED),
      );
    } catch {
      finish(JSON.stringify(FAILED));
    }
  });
  watcher.on("error", () => finish(JSON.stringify(FAILED)));
  const deadline = setTimeout(() => finish(JSON.stringify(FAILED)), COMMAND_LIMIT_MS);
  if (app.requestSingleInstanceLock(command)) finish();
}

/** Register before the first await. A normal launch promotes a command-only owner. */
export function serveUpdateCommands(
  open: OpenUpdates,
  system: MainOperatingSystem,
  command: UpdateCommand | undefined,
  start: (
    args: readonly string[],
    handleUpdate: (data: unknown) => boolean,
    afterUpdates: (done: () => void) => void,
  ) => void,
): void {
  let commandOnly = command !== undefined;
  let requests = 0;
  let settled: (() => void) | undefined;
  const afterUpdates = (done: () => void): void => {
    if (requests === 0) done();
    else settled = done;
  };
  const promote = (args: readonly string[]): void => {
    if (!commandOnly) return;
    commandOnly = false;
    app.removeListener("open-url", onLink);
    app.removeListener("second-instance", receive);
    start(args, handleUpdate, afterUpdates);
  };
  const onLink = (event: Electron.Event, address: string): void => {
    event.preventDefault();
    promote([address]);
  };
  const receive = (_event: Electron.Event, args: string[], _cwd: string, data: unknown): void => {
    if (!handleUpdate(data)) promote(args);
  };
  const answer = async (request: UpdateCommand): Promise<AppUpdateReply> => {
    if (request.program !== process.execPath || request.version !== app.getVersion()) return FAILED;
    try {
      return await (await open()).request(request.action);
    } catch {
      return FAILED;
    }
  };
  const finished = (): void => {
    requests--;
    if (requests !== 0) return;
    if (commandOnly) {
      app.releaseSingleInstanceLock();
      app.quit();
    } else {
      const done = settled;
      settled = undefined;
      done?.();
    }
  };
  const handleUpdate = (data: unknown): boolean => {
    if (!app.isPackaged || !system.loginAgent) return false;
    const parsed = REQUEST.safeParse(data);
    if (!parsed.success) return false;
    const request = parsed.data;
    const folder = replyFolder(request);
    const handle = async (): Promise<void> => {
      if (!readOwnedPath(folder, "privateFolder")) return;
      const result = await answer(request);
      if (readOwnedPath(folder, "privateFolder")) {
        // An ephemeral answer is consumed as soon as it appears. A compact
        // line is the same framing the command owner writes to stdout.
        await writeOwnerOnlyFile(path.join(folder, REPLY), JSON.stringify(result), {
          flushesFolderAfterRename: false,
        });
      }
    };
    requests++;
    void handle()
      .catch(() => {
        console.error("Could not deliver the private update reply.");
      })
      .finally(finished);
    return true;
  };
  if (command !== undefined) {
    app.on("open-url", onLink);
    app.on("second-instance", receive);
    requests++;
    void answer(command)
      .then((result) => printUpdateAnswer(JSON.stringify(result), false))
      .finally(finished);
  } else {
    start(process.argv.slice(1), handleUpdate, afterUpdates);
  }
}

function printUpdateAnswer(text: string, quit: boolean): Promise<void> {
  return new Promise<void>((resolve) => {
    // Ctrl-C may have closed just the caller while this process became the app.
    process.stdout.once("error", reportBrokenReply);
    process.stdout.write(text.trim() + "\n", (failure) => {
      if (!failure) process.stdout.off("error", reportBrokenReply);
      resolve();
      if (quit) app.quit();
    });
  });
}

function reportBrokenReply(): void {
  console.error("The update command closed before its answer.");
}
