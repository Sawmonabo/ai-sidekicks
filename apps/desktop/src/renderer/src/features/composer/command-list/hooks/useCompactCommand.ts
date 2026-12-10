// `/compact` for one mounted composer: the palette entry and `/` row, contributed while a session
// the wire takes is addressed, and the line handler the composer's executor runs it with. With no
// such session there is nothing to compact, so the word is neither listed nor run, and a typed
// `/compact` goes the way of any other message.

import { useMemo } from "react";

import { COMPACT_COMMAND_NAME } from "#renderer/lib/compaction.js";
import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import type { CommandDefinition } from "#renderer/registries/commands/definition.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { FollowedSessionContext } from "#renderer/features/composer/followed-session-context.js";
import type { ComposerCommandLine } from "#renderer/features/composer/types.js";
import type { ComposerCommandLineHandlers } from "../line-handlers.js";
import { compactCommandDefinition, compactFromLine } from "../compaction.js";

/**
 * Contribute `/compact` for `sessionId` while mounted, and hand back its line handler, keyed by
 * the command's id so the map claims no name the console does not list.
 */
export function useCompactCommand(input: {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly sessionContext: FollowedSessionContext;
}): ComposerCommandLineHandlers {
  const { bridge, sessionContext } = input;
  const sessionId = readSessionId(input.sessionId);
  const commands = useMemo<readonly CommandDefinition[]>(
    () => (sessionId === undefined ? [] : [compactCommandDefinition(bridge, sessionId)]),
    [bridge, sessionId],
  );
  useRegisterCommands(COMPACT_COMMAND_OWNER, commands);
  return useMemo<ComposerCommandLineHandlers>(() => {
    if (sessionId === undefined) {
      return new Map();
    }
    return new Map([
      [
        COMPACT_COMMAND_NAME,
        (line: ComposerCommandLine) => compactFromLine(line, { bridge, sessionId, sessionContext }),
      ],
    ]);
  }, [bridge, sessionId, sessionContext]);
}

/** The owner `/compact` is contributed under. One per composer, one live at a time. */
const COMPACT_COMMAND_OWNER = "composer-compaction";
