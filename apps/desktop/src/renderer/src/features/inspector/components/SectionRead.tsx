import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { autoMemoryChanges } from "#renderer/services/daemon/session/inspector.js";
import type { InspectorSection } from "#renderer/store/window/pane-open-requests.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";

const TRIGGERS = {
  memory: [
    "agent.providerBinding.changed",
    "agent.run.providerInitialized",
    "agent.turn.started",
    "agent.run.completed",
    "session.notice.posted",
  ],
  hooks: ["agent.providerBinding.changed", "agent.run.providerInitialized"],
  rules: ["agent.providerBinding.changed", "approval.rule.remembered", "approval.rule.revoked"],
} satisfies Record<InspectorSection, SessionEventType[]>;

/** Only an open section reads, retaining the file tokens minted with the corresponding reply. */
export function SectionRead<Value>(
  props: SectionContents<Value> & {
    readonly session: SessionStore;
    readonly load: (signal: AbortSignal) => Promise<DaemonReply<Value>>;
  },
): React.JSX.Element {
  const { session, section, load } = props;
  const clock = useClock();
  const bridge = usePlatformBridge();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    section,
    () =>
      new PushDrivenRead({
        clock,
        origin: "inspector-" + section,
        shouldRetryFailedReads: section !== "memory",
        read: async (signal) => {
          const reply = await load(signal);
          if (reply.status === "refused") throw new RefusalError(reply.refusal);
          return reply;
        },
        subscribe: (refresh) => {
          const release = subscribeToSessionEventKinds(session, TRIGGERS[section], refresh);
          const unsubscribe =
            section === "memory" ? autoMemoryChanges(session).subscribe(refresh) : undefined;
          return () => {
            unsubscribe?.();
            release();
          };
        },
      }),
  );
  // Keep the pending press and its result mounted even if its own reread fails.
  if (props.section === "memory" && state.kind !== "not-loaded") {
    return <>{props.children(state.kind === "loaded" ? state.value : undefined)}</>;
  }
  if (state.kind === "loaded")
    return <>{props.children(state.value, () => read.refresh("terminal-event"))}</>;
  if (state.kind === "failed")
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail={refusedActWords("load " + section, state.refusal)}
        attempt={state.refusal}
        isQuiet
        onTryAgain={
          state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined
        }
      />
    );
  return <LoadingNotice clock={clock} title="Loading…" placement="block" />;
}

type SectionReply<Value> = Extract<DaemonReply<Value>, { status: "served" }>;
type SectionContents<Value> =
  | {
      readonly section: "memory";
      readonly children: (reply: SectionReply<Value> | undefined) => React.ReactNode;
    }
  | {
      readonly section: Exclude<InspectorSection, "memory">;
      readonly children: (reply: SectionReply<Value>, refresh: () => void) => React.ReactNode;
    };
