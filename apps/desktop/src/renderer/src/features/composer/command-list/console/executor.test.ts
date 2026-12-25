// The composer keeps a refusal beside its command. The palette's toast stays empty.

import { afterEach, describe, expect, it, vi } from "vitest";

import { windowDiagnosticCapture } from "#renderer/lib/diagnostic-capture/capture.js";
import { RefusalError, refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { publishCommandRefusalSink } from "#renderer/registries/commands/refusal.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { DEFAULT_ROUTE } from "#renderer/routing/routes.js";
import { createConsoleCommandExecutor } from "./executor.js";
import { LINE_READING_COMMAND_IDS, type ComposerCommandLineHandlers } from "../line-handlers.js";
import { readComposerCommands } from "../registry-view.js";

const FAILING_COMMAND_ID = "composer-executor-test.failing";

const registeredIds: string[] = [];

function registerCommand(command: {
  readonly id: string;
  readonly title?: string;
  readonly name?: string;
  readonly when?: string;
  readonly run: () => void | Promise<void>;
}): void {
  commandRegistry.register({
    id: command.id,
    title: command.title ?? "Run the executor test",
    group: "Test",
    ...(command.name === undefined ? {} : { name: command.name }),
    ...(command.when === undefined ? {} : { when: command.when }),
    run: command.run,
  });
  registeredIds.push(command.id);
}

/** The window's toast as a list of what it was handed, published until the case ends. */
function toastSink(): Refusal[] {
  const stated: Refusal[] = [];
  withdrawals.push(
    publishCommandRefusalSink(() => () => (refusal) => {
      if (refusal) stated.push(refusal);
    }),
  );
  return stated;
}

const withdrawals: (() => void)[] = [];

function executorOverConsoleRegistry(handlers: ComposerCommandLineHandlers = new Map()) {
  return createConsoleCommandExecutor({
    readCommands: () => readComposerCommands(DEFAULT_ROUTE),
    readCommandLineHandlers: () => handlers,
    lineReadingCommandIds: LINE_READING_COMMAND_IDS,
  });
}

/** One line as the router builds it. */
function commandLine(commandName: string) {
  return { commandName, text: `/${commandName}` };
}

afterEach(() => {
  for (const withdraw of withdrawals.splice(0)) {
    withdraw();
  }
  for (const commandId of registeredIds.splice(0)) {
    commandRegistry.unregister(commandId);
  }
  vi.restoreAllMocks();
});

describe("createConsoleCommandExecutor", () => {
  it("states a rejecting command in its own name, its cause captured, never applied", async () => {
    registerCommand({
      id: FAILING_COMMAND_ID,
      run: () => Promise.reject(new Error("the act did not complete")),
    });
    const toast = toastSink();
    const recorded = vi.spyOn(windowDiagnosticCapture, "record");

    const outcome = await executorOverConsoleRegistry()(commandLine(FAILING_COMMAND_ID));

    expect(outcome).toMatchObject({
      status: "refused",
      refusal: { detail: "Couldn't run the executor test" },
    });
    expect(toast).toHaveLength(0);
    expect(recorded).toHaveBeenCalledWith(
      expect.objectContaining({
        detail: `${FAILING_COMMAND_ID}: the act did not complete`,
      }),
    );
  });

  it("names a refused command with only a known plain cause, never the service's sentence", async () => {
    const cause = "Run 019b7a20-0280-75e5-8510-ada11a5a5999 already ended";
    registerCommand({
      id: "test.stopRun",
      title: "Stop run",
      run: () => {
        throw new RefusalError(refuse("runs", "provider.account.notAuthenticated", cause));
      },
    });
    registerCommand({
      id: "test.undo",
      title: "Undo",
      name: "Undo changes",
      run: () => Promise.reject(refuse("daemon", "session.restoreFailed", cause)),
    });
    const toast = toastSink();
    const recorded = vi.spyOn(windowDiagnosticCapture, "record");
    const executor = executorOverConsoleRegistry();

    expect(await executor(commandLine("test.stopRun"))).toMatchObject({
      status: "refused",
      refusal: { detail: "Couldn't stop run · Login expired" },
    });
    expect(await executor(commandLine("test.undo"))).toMatchObject({
      status: "refused",
      refusal: { detail: "Couldn't undo changes" },
    });
    expect(toast).toHaveLength(0);
    // A cause drawn in words is not captured as a defect.
    expect(recorded).not.toHaveBeenCalled();
  });
});

describe("a command that reads arguments off its own line", () => {
  it("is reached through its handler rather than through the registry's invoke", async () => {
    // The registry never gets the typed line, so `invoke` would run it with the line dropped.
    const invoked = vi.fn();
    const handled = vi.fn(async () => ({ status: "applied" }) as const);
    registerCommand({ id: "test.withArguments", run: invoked });

    const outcome = await executorOverConsoleRegistry(new Map([["test.withArguments", handled]]))({
      commandName: "test.withArguments",
      text: "/test.withArguments a name",
    });

    expect(outcome).toStrictEqual({ status: "applied" });
    expect(handled).toHaveBeenCalledWith({
      commandName: "test.withArguments",
      text: "/test.withArguments a name",
    });
    expect(invoked).not.toHaveBeenCalled();
  });
});

describe("a command handler that fails", () => {
  it("returns a rejected handler's failure to the composer", async () => {
    registerCommand({ id: "test.rejectingHandler", run: vi.fn() });
    const toast = toastSink();
    const executor = executorOverConsoleRegistry(
      new Map([["test.rejectingHandler", () => Promise.reject(new Error("the wire went away"))]]),
    );

    const outcome = await executor(commandLine("test.rejectingHandler"));

    expect(outcome).toMatchObject({ status: "refused", refusal: { code: "command-failed" } });
    expect(toast).toHaveLength(0);
  });
});
