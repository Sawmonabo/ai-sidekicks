import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import type { SessionCostReceipt } from "@ai-sidekicks/contracts/session/cost";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { voices } from "#renderer/services/voice/controller.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { LimitRow } from "./LimitRow.js";
import { costLines, sessionLimits } from "./reading.js";
import "./CostSection.css";

/** Show only committed receipt amounts, refreshing when a request is priced or a call ends. */
export function CostSection({
  session,
  requests,
  checkoutId,
}: {
  readonly session: SessionStore;
  readonly checkoutId: string;
  readonly requests: PaneOpenRequests;
}): React.JSX.Element {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    session.sessionId,
    () =>
      new PushDrivenRead<SessionCostReceipt>({
        clock,
        origin: "session-cost",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(
              bridge,
              "session.costReceipt.read",
              { sessionId: heldIdAsWireId(session.sessionId) },
              { signal },
            ),
          ),
        subscribe: (refresh) => {
          const release = subscribeToSessionEventKinds(
            session,
            ["usage.cost.updated", "session.notice.posted", "session.spendLimit.reached"],
            refresh,
          );
          const stop = voices.acquire(bridge).subscribeCalls((id) => {
            if (id === session.sessionId) refresh();
          });
          return () => {
            stop();
            release();
          };
        },
      }),
  );
  const receipt = state.kind === "loaded" ? state.value : undefined;
  const needsNames = receipt?.providers.some((provider) => provider.accounts.length > 0) === true;
  const registry = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    needsNames ? session.sessionId : undefined,
    () => (needsNames ? createProviderAccountRead(bridge, clock) : undefined),
  );
  const providers = useProviderSections();
  const steps = useSessionStore(session, (held) => held.maxStepsPerTurn);
  const rows = receipt
    ? costLines(
        receipt,
        providers,
        registry.state.kind === "loaded" ? registry.state.value.accounts : undefined,
      )
    : [];
  const limits = receipt ? sessionLimits(receipt, steps) : [];
  const copy = useClipboardCopy(() => ({
    text: [
      ...rows.map((row) => [row.name, row.quantity, row.amount].filter(Boolean).join(" · ")),
      ...limits.map((row) => `${row.name} · ${row.label}`),
    ].join("\n"),
  }));
  const refresh = (): void => read.refresh("user-request");

  return (
    <section aria-label="Cost" className="meridian-cost">
      <header className="meridian-cost__row">
        <h3>Cost</h3>
        {receipt ? <CopyButton label="Copy" clipboardCopy={copy} /> : null}
      </header>
      {state.kind === "not-loaded" ? (
        <LoadingNotice placement="inline" clock={clock} title="Loading…" />
      ) : null}
      {state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load cost", state.refusal)}
          onTryAgain={refresh}
        />
      ) : null}
      {registry.state.kind === "failed" ? (
        <InlineRefusal
          code={registry.state.refusal.code}
          detail={refusedActWords("load accounts", registry.state.refusal)}
          onTryAgain={() => registry.read?.refresh("user-request")}
        />
      ) : null}
      {rows.map((row) =>
        row.heading ? (
          <h4 key={row.key}>{row.name}</h4>
        ) : (
          <div className="meridian-cost__row" key={row.key}>
            <HoverLabel text={row.name} textRole="visible-text">
              <span className="meridian-cost__name">{row.name}</span>
            </HoverLabel>
            <span className="meridian-cost__figures">
              {row.quantity ? <WireFigure value={row.quantity} /> : null}
              {row.amount ? <WireFigure value={row.amount} /> : null}
            </span>
          </div>
        ),
      )}
      {limits.map((limit) => (
        <LimitRow
          requests={requests}
          checkoutId={checkoutId}
          key={limit.kind}
          session={session}
          limit={limit}
          refresh={refresh}
        />
      ))}
    </section>
  );
}
