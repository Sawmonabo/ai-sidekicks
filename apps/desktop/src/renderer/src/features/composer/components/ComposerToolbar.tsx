// The composer's toolbar: the chips and Attach its host hands in, and the context ring, drawn from
// the session's one context reading the composer follows, whether or not a run is addressed.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import type { SessionCompactionBound } from "@ai-sidekicks/contracts/session/inspector";
import { useSyncExternalStore } from "react";
import { leadChangeFor } from "../chips/lead-change.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import type { FollowedSessionContext } from "../followed-session-context.js";
import { ComposerMeterStrip } from "./ComposerMeterStrip.js";

/** What the toolbar draws: the session's reading, and its chips and Attach where it has them. */
export type ComposerToolbarProps = ComposerProps & {
  /** The session's followed context reading, which the ring draws. */
  readonly sessionContext: FollowedSessionContext;
  readonly compaction?: SessionCompactionBound | undefined;
  readonly chips?: React.ReactNode;
  readonly attach?: React.ReactNode;
};

/** The composer's toolbar: its chips, Attach, and how full the conversation is. */
export function ComposerToolbar(props: ComposerToolbarProps): React.JSX.Element {
  const { sessionContext } = props;
  const locked = useConversationLock() !== undefined;
  const changes = leadChangeFor(props.sessionStore);
  const { isWriting } = useSyncExternalStore(changes.subscribe, changes.snapshot);
  const contextReading = useSyncExternalStore(
    sessionContext.subscribe,
    sessionContext.readNewest,
    sessionContext.readNewest,
  );
  const windowTokens = contextReading?.compaction?.modelWindowTokens;

  return (
    <ComposerMeterStrip
      compaction={props.compaction}
      contextReading={contextReading}
      onBoundChange={
        locked || contextReading === undefined || windowTokens === undefined || isWriting
          ? undefined
          : (percent) =>
              void changes.write("change compaction", () =>
                callDaemon(props.bridge, "session.autoCompact.update", {
                  sessionId: contextReading.sessionId,
                  provider: contextReading.provider,
                  modelWindowTokens: windowTokens,
                  percent,
                }),
              )
      }
      chips={props.chips}
      attach={props.attach}
    />
  );
}
