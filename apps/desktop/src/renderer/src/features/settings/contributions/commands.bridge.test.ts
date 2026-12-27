// The palette's bridge-backed commands. A refused act is rendered, not dropped; the cases run
// against the fixture bridge, whose `native.copyToClipboard` resolves.

import { describe, expect, it } from "vitest";
import type { ClipboardContent } from "#shared/preload-api.js";
import {
  createFixtureBridge,
  type FixtureBridge,
} from "#renderer/services/platform/bridge.fixture.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { buildBridgeCommands } from "./commands.js";
import { FIRST_RUN_SCENARIO } from "#fixtures/scenarios/first-run.js";

function fixtureBridge(): FixtureBridge["bridge"] {
  return createFixtureBridge({ scenario: FIRST_RUN_SCENARIO }).bridge;
}

function commandById(commands: readonly CommandDefinition[], commandId: string): CommandDefinition {
  const command = commands.find((candidate) => candidate.id === commandId);
  if (command === undefined) {
    throw new Error(`the builder produced no command named ${commandId}`);
  }
  return command;
}

describe("palette bridge commands — a refused act is rendered, never dropped", () => {
  it("reports only the command name when the bridge rejects", async () => {
    const bridge = fixtureBridge();
    const unanswered: PlatformBridge = {
      ...bridge,
      update: {
        ...bridge.update,
        requestCheck: () =>
          Promise.reject(
            new Error(
              "Error invoking remote method 'update.requestCheck': " +
                "Error: No handler registered for 'update.requestCheck'",
            ),
          ),
      },
    };
    const commands = buildBridgeCommands(unanswered);
    await expect(commandById(commands, "bridge.checkForUpdates").run()).rejects.toMatchObject({
      refusal: { code: "command-failed", detail: "Couldn't check for updates" },
    });
  });

  it("handles a bridge that throws before returning a promise", async () => {
    // A member that throws before it returns a promise must land on the same sink as one that
    // rejects. Negative control for a boundary attached to the returned promise, which the
    // throw would escape.
    const bridge = fixtureBridge();
    const throwing: PlatformBridge = {
      ...bridge,
      update: {
        ...bridge.update,
        requestCheck: () => {
          throw new Error("update.requestCheck is not implemented");
        },
      },
    };
    const commands = buildBridgeCommands(throwing);
    await expect(commandById(commands, "bridge.checkForUpdates").run()).rejects.toMatchObject({
      refusal: { code: "command-failed", detail: "Couldn't check for updates" },
    });
  });

  it("copies the meta the bridge reports rather than the host's own", async () => {
    // The command must read `app` off the bridge: the fixture pins that meta, and a command
    // reading `navigator` would pass every assertion above.
    let copied: ClipboardContent | undefined;
    const bridge = fixtureBridge();
    const instrumented: PlatformBridge = {
      ...bridge,
      native: {
        ...bridge.native,
        copyToClipboard: async (content) => {
          copied = content;
        },
      },
    };
    const commands = buildBridgeCommands(instrumented);

    await commandById(commands, "bridge.copyBuildDetails").run();

    const { version, platform, arch, locale } = bridge.app;
    expect(copied).toStrictEqual({
      text: `AI Sidekicks ${version} — ${platform}/${arch} — ${locale}`,
    });
  });
});
