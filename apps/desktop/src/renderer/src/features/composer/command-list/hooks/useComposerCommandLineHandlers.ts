// The commands one composer runs from its own line, built once for the composer: `/workflow run
// <name>` starts the named workflow in its session and `/compact` compacts it. Send runs a typed
// line through them, and the command list sends a picked row through Send when its command is one
// of them.

import { useMemo } from "react";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { FollowedSessionContext } from "../../followed-session-context.js";
import { useCompactCommand } from "../compaction/hooks/useCompactCommand.js";
import type { ComposerCommandLineHandlers } from "../line-handlers.js";
import { useWorkflowStartHandlers } from "../workflow/hooks/useWorkflowStartHandlers.js";
import type { WorkflowStartOperations } from "../workflow/start-from-line.js";

/** Contribute the composer's line commands while mounted, and hand back their line handlers. */
export function useComposerCommandLineHandlers(input: {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  /** The two calls a typed `/workflow run <name>` makes: the definition read and the start. */
  readonly workflowStartOperations: WorkflowStartOperations;
  /** The session's context reading, whose compaction starting clears a sent `/compact`. */
  readonly sessionContext: FollowedSessionContext;
}): ComposerCommandLineHandlers {
  const workflowStartHandlers = useWorkflowStartHandlers({
    operations: input.workflowStartOperations,
    sessionId: input.sessionId,
  });
  const compactHandlers = useCompactCommand({
    bridge: input.bridge,
    sessionId: input.sessionId,
    sessionContext: input.sessionContext,
  });
  return useMemo<ComposerCommandLineHandlers>(
    () => new Map([...workflowStartHandlers, ...compactHandlers]),
    [workflowStartHandlers, compactHandlers],
  );
}
