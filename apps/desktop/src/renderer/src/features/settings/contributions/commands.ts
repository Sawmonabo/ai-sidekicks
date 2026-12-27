import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { commandFailedRefusal } from "#renderer/registries/commands/refusal.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { copyShortText } from "#renderer/services/platform/clipboard/late-copy.js";

/** The install's palette actions. Bridge exceptions can carry internal IPC details. */
export function buildBridgeCommands(bridge: PlatformBridge): readonly CommandDefinition[] {
  const { update } = bridge;
  return [
    {
      id: "bridge.copyBuildDetails",
      title: "Copy build details",
      group: "Help",
      keywords: [
        "version",
        "platform",
        ...(bridge.app.arch === undefined ? [] : ["architecture"]),
        "locale",
        "diagnostics",
        "bug report",
      ],
      run: async () => {
        const { version, platform, arch, locale } = bridge.app;
        await copyShortText(bridge, {
          text: `AI Sidekicks ${version} — ${arch ? `${platform}/${arch}` : platform} — ${locale}`,
        });
      },
    },
    ...(update
      ? [
          {
            id: "bridge.checkForUpdates",
            title: "Check for updates",
            group: "Help",
            keywords: ["update", "upgrade", "release", "version"],
            run: async () => {
              await update.requestCheck();
            },
          },
        ]
      : []),
  ].map((command) => ({
    ...command,
    run: async () => {
      try {
        await command.run();
      } catch {
        throw new RefusalError(commandFailedRefusal("palette-bridge-command", command, undefined));
      }
    },
  }));
}
