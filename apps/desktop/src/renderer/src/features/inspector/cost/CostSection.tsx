import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import type { SessionCostReceipt } from "@ai-sidekicks/contracts/session/cost";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { sessionContextFeed } from "#renderer/services/daemon/session/context-reading.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";
import { useInspectorHeading } from "../hooks/useInspectorHeading.js";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { LimitRow } from "./LimitRow.js";
import { costLines, sessionLimits } from "./reading.js";
import "./CostSection.css";

const UNREADABLE_FILE = "Couldn't read";

/** Show only committed receipt amounts, refreshing when a request is priced or a call ends. */
export function CostSection({
  session,
  requests,
  checkoutId,
  registry,
}: {
  readonly session: SessionStore;
  readonly checkoutId: string;
  readonly registry: ProviderAccountListResponse | undefined;
  readonly requests: PaneOpenRequests;
}): React.JSX.Element {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const feed = sessionContextFeed(bridge, session, heldIdAsWireId<SessionId>(session.sessionId));
  const unreadable = useSharedFeedState(feed, undefined, (current) => current?.unreadableUsageFile);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    structuralKey([
      session.sessionId,
      ...(registry?.accounts.flatMap(({ accountId, billingMode }) => [accountId, billingMode]) ??
        []),
    ]),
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
            [
              "usage.tokenCount.recorded",
              "usage.cost.updated",
              "session.notice.posted",
              "session.spendLimit.reached",
            ],
            refresh,
          );
          let seen = feed.state?.costChange;
          const stop = feed.watch(() => {
            if (seen === feed.state?.costChange) return;
            seen = feed.state?.costChange;
            refresh();
          });
          return () => {
            stop();
            release();
          };
        },
      }),
  );
  const receipt = state.kind === "loaded" ? state.value : undefined;
  const heading = useInspectorHeading<HTMLHeadingElement>(session, "usage");
  const providers = useProviderSections();
  const steps = useSessionStore(session, (held) => held.maxStepsPerTurn);
  const rows = receipt ? costLines(receipt, providers, registry?.accounts) : [];
  const limits = receipt ? sessionLimits(receipt, steps) : [];
  const copy = useClipboardCopy(() => ({
    text: rows
      .map((row) => [row.name, row.quantity, row.amount, row.billing].filter(Boolean).join(" · "))
      .join("\n"),
  }));
  const refresh = (): void => read.refresh("user-request");

  return (
    <section aria-label="Cost" className="meridian-cost">
      <header className="meridian-cost__row">
        <h3 ref={heading} tabIndex={-1}>
          Cost
        </h3>
        {receipt ? <CopyButton label="Copy" clipboardCopy={copy} /> : null}
      </header>
      {state.kind === "not-loaded" ? (
        <LoadingNotice placement="inline" clock={clock} title="Loading…" />
      ) : null}
      {state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load cost", state.refusal)}
          isQuiet
          attempt={state.refusal}
          onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
        />
      ) : null}
      <StandingContent isOpening={unreadable === undefined}>
        {unreadable ? (
          <AnnouncedLine
            element="div"
            className="meridian-cost__row"
            words={`${UNREADABLE_FILE} ${unreadable}`}
            politeness="assertive"
          >
            <HoverLabel text={unreadable} textRole="visible-text">
              <span className="meridian-cost__name">
                {UNREADABLE_FILE} <bdi>{unreadable}</bdi>
              </span>
            </HoverLabel>
          </AnnouncedLine>
        ) : null}
      </StandingContent>
      {rows.map((row) =>
        row.heading ? (
          <h4 key={row.key}>{row.name}</h4>
        ) : row.explanation ? (
          <HoverLabel key={row.key} text={row.explanation} textRole="description">
            <span className="meridian-cost__note">{row.name}</span>
          </HoverLabel>
        ) : (
          <div className="meridian-cost__row" key={row.key}>
            <HoverLabel text={row.name} textRole="visible-text">
              <span className="meridian-cost__name">{row.name}</span>
            </HoverLabel>
            <span className="meridian-cost__figures">
              {row.quantity ? <WireFigure value={row.quantity} /> : null}
              {row.amount ? <WireFigure value={row.amount} /> : null}
              {row.billing ? <span className="meridian-cost__note">{row.billing}</span> : null}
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
