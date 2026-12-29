import { AGENT_PROVIDER_BINDING_CHANGED_EVENT } from "@ai-sidekicks/contracts/agent/provider-binding";
import type { ChildRunLink } from "@ai-sidekicks/contracts/orchestration";
import { useCallback, useEffect, useMemo, useSyncExternalStore } from "react";

import {
  useSessionPartition,
  useSessionStore,
} from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { historicalProviderName } from "#renderer/store/providers/name.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { readLeadAgentId, leadProviderAt } from "#renderer/services/daemon/session/event/agents.js";
import { useMachineSettingsStore } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import { useSettingsFilePlaces } from "../../system-messages/hooks/useSettingsFilePlaces.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import { selectStandingEvents, selectTranscript } from "#renderer/store/session/selectors.js";
import { type SessionStoreState } from "#renderer/store/session/state.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { SentMessagePlacement, type PlacedQueue, type WaitingRow } from "../../queue/placement.js";
import { type RunEntitiesByRunId } from "../../runs/groups.js";
import { DispatchLaunches, type DispatchScope } from "../../dispatches/launches.js";
import { type SystemMessageContext } from "../../system-messages/kinds.js";
import { namesSwitchedAccount } from "../../system-messages/binding.js";
import { TranscriptWindowDerivation, type TranscriptWindowModel } from "../transcript-window.js";

/**
 * One session's log window unfurled, the waiting rows that follow it, and the derivation that keeps
 * both across the store's revisions.
 */
export interface TranscriptProjection {
  /** The log's rows, with no waiting row among them: what the run group fold reads. */
  readonly logWindow: TranscriptWindowModel;
  /** The same rows before the current text continuation, for grouping and disclosure. */
  readonly structureWindow: TranscriptWindowModel;
  readonly continuation: TranscriptWindowDerivation["continuation"];
  readonly childLinks: readonly ChildRunLink[];
  readonly childLinksPending: boolean;
  /** Child conversations and verified launches, including for reads outside the viewport. */
  readonly dispatchScope: DispatchScope;
  readonly handBackLabels: ReadonlyMap<string, string>;
  /** The waiting rows' events, in the order drawn, which follow every row of `logWindow`. */
  readonly waitingTail: readonly ProjectedSessionEvent[];
  /** The waiting rows by key, in the order drawn. */
  readonly waitingRowByKey: ReadonlyMap<string, WaitingRow>;
  /** The key a log event drawn under a send's key is drawn under, by the event's id. */
  readonly rowKeyByEventId: ReadonlyMap<string, string>;
  /** The store's run entities the window's run groups read, for a reader deriving a window too. */
  readonly runEntities: RunEntitiesByRunId;
  /**
   * Derives a store transcript through the session's one derivation, its messages placed as the
   * window's are: the transcript derived before the feed's render is not derived again in it.
   */
  readonly deriveHeldWindow: (
    transcript: readonly ProjectedSessionEvent[],
  ) => TranscriptWindowModel;
  /**
   * Events read back from the log with the messages placed as the window's are, so a row a read
   * derives carries the key the window drew it under.
   */
  readonly placeSentMessages: (
    events: readonly ProjectedSessionEvent[],
  ) => readonly ProjectedSessionEvent[];
  /** The context used to word system messages in this window and in any copied pages. */
  readonly messageContext: SystemMessageContext;
}

/**
 * Subscribe to one session's log and project it with every run group's member rows unfurled, so
 * Find counts the rows a closed run group's fold would hide. Subscribes to `transcript`, which the
 * store replaces just when it admits an event, to the run partition, whose facts the run groups'
 * headers read, and to the messages this window sent, which `queueItems` and `retriedItemFrom`,
 * the session's queue as its reading stands, place with them.
 */
export function useTranscriptProjection(
  sessionStore: SessionStore,
  queueItems: PlacedQueue["items"],
  retriedItemFrom: PlacedQueue["retriedItemFrom"],
  child?: ChildRunLink,
  parentStore: SessionStore = sessionStore,
): TranscriptProjection {
  const transcript = useSessionStore(sessionStore, selectTranscript);
  const isTailLive = useSessionStore(sessionStore, selectIsTailLive);
  const runEntities = useSessionPartition(sessionStore, "run");
  const approvals = useSessionPartition(parentStore, "approval");
  const { sentMessages } = sessionStore;
  const { entries: sentEntries, handBackFailures } = useSyncExternalStore(
    sentMessages.subscribe,
    sentMessages.transcript,
  );
  const held = sessionStore.heldValues.valueOf(HELD_WINDOW, () => ({
    derivation: new TranscriptWindowDerivation(),
    dispatchScope: new DispatchLaunches(),
    placement: new SentMessagePlacement(sessionStore.sessionId),
  }));
  const providers = useProviderSections();
  const standingEvents = useSessionStore(sessionStore, selectStandingEvents);
  const providerAt = useCallback(
    (events: readonly ProjectedSessionEvent[], index: number) => {
      const provider =
        child === undefined
          ? leadProviderAt(standingEvents, events, index)
          : child.head.providerName;
      return provider === undefined ? undefined : historicalProviderName(providers, provider);
    },
    [child, providers, standingEvents],
  );
  const { hasUnanswered } = sentMessages;
  const queue = useMemo<PlacedQueue>(
    () => ({
      items: queueItems,
      retriedItemFrom,
      child,
      providerAt,
      hasUnanswered,
      handBackFailures,
    }),
    [queueItems, retriedItemFrom, child, providerAt, hasUnanswered, handBackFailures],
  );
  const agentId = useMemo(
    () =>
      child === undefined
        ? readLeadAgentId(standingEvents)
        : child.kind === "run"
          ? child.agentId
          : undefined,
    [standingEvents, child],
  );
  const places = useSettingsFilePlaces(sessionStore.sessionId, transcript);
  const clock = useClock();
  const bridge = usePlatformBridge();
  const locale = useClockLocale();
  const usageRow = useMemo(() => {
    if (child !== undefined) return undefined;
    const latest = standingEvents.find(
      (event) => payloadOf(event, "session.notice.posted")?.kind === "usageNoticeChanged",
    );
    if (!latest) return undefined;
    const state = payloadOf(latest, "session.notice.posted");
    if (state?.kind !== "usageNoticeChanged" || !state.notice.card || state.inheritedFromParent)
      return undefined;
    const superseded = standingEvents.some((event) => {
      const change = payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT);
      return (
        change !== undefined &&
        !change.inheritedFromParent &&
        change.agentId === agentId &&
        event.sequence > latest.sequence &&
        (change.landedProviderAccountId !== state.notice.account.accountId ||
          change.to.providerName !== change.from.providerName ||
          change.to.modelId !== change.from.modelId)
      );
    });
    return superseded ? undefined : latest.id;
  }, [agentId, child, standingEvents]);
  const offer = standingEvents.find(
    (event) => payloadOf(event, "session.notice.posted")?.kind === "lowerCreditModelOffered",
  );
  const preferences = useMachineSettingsStore(bridge, offer !== undefined);
  const readDismissal = () =>
    preferences.value?.snapshot().reading?.settings.lowerCreditModelDismissed;
  const dismissed = useSyncExternalStore(preferences.subscribe, readDismissal, readDismissal);
  const lowerCredit = useMemo<SystemMessageContext["lowerCredit"]>(() => {
    if (!offer || child !== undefined) return undefined;
    const reply = standingEvents.find(
      (event) => payloadOf(event, "session.notice.posted")?.kind === "lowerCreditModelAnswered",
    );
    const answer = reply && payloadOf(reply, "session.notice.posted");
    const pending = standingEvents.some((event) => {
      const usage = payloadOf(event, "session.notice.posted");
      return (
        event.sequence > offer.sequence &&
        usage?.kind === "usageNoticeChanged" &&
        usage.notice.route?.phase === "accepting"
      );
    });
    const changed = standingEvents.some((event) => {
      if (event.sequence <= offer.sequence) return false;
      const change = payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT);
      if (change && change.agentId === agentId && !change.inheritedFromParent) return true;
      const usage = payloadOf(event, "session.notice.posted");
      return (
        usage?.kind === "usageNoticeChanged" &&
        usage.notice.route !== undefined &&
        usage.notice.route.phase !== "accepting"
      );
    });
    return {
      row: offer.id,
      answer: answer?.kind === "lowerCreditModelAnswered" ? answer : undefined,
      dismissed,
      active: !changed && usageRow === undefined,
      pending,
    };
  }, [offer, child, standingEvents, agentId, dismissed, usageRow]);
  const needsAccounts = useMemo(
    () => usageRow !== undefined || transcript.some(namesSwitchedAccount),
    [usageRow, transcript],
  );
  const registry = useProviderAccountRead(bridge, clock, needsAccounts);
  const accounts = registry.state.kind === "loaded" ? registry.state.value.accounts : undefined;
  const links = useSessionChildRunLinks(parentStore, () =>
    createChildRunLinks(bridge, parentStore, clock, readChildRunLinks),
  );
  const children = usePushDrivenRead(links);
  const childLinksPending = children.kind === "not-loaded";
  const childLinks = children.kind === "loaded" ? children.value.children : NO_CHILDREN;
  const dispatchScope = useMemo(
    () => held.dispatchScope.read(childLinks, child),
    [held, childLinks, child],
  );
  const counts = children.kind === "loaded" ? children.value.interruptedTurns : undefined;
  const interruptedTurns = useMemo(
    () => new Map(counts?.map(({ rowId, live }) => [rowId, live] as const)),
    [counts],
  );
  const childRunId = child?.childRunId;
  const messageContext = useMemo<SystemMessageContext>(
    () => ({
      providers,
      lowerCredit,
      usageRow,
      agentId,
      childRunId,
      places,
      interruptedTurns,
      accounts,
      locale,
      approvals,
    }),
    [
      providers,
      lowerCredit,
      usageRow,
      agentId,
      childRunId,
      places,
      interruptedTurns,
      accounts,
      locale,
      approvals,
    ],
  );
  const deriveHeldWindow = useCallback(
    (heldTranscript: readonly ProjectedSessionEvent[]) =>
      held.derivation.derive(
        held.placement.place(heldTranscript, sentEntries, queue, isTailLive).events,
        runEntities,
        messageContext,
        dispatchScope,
      ),
    [held, sentEntries, queue, isTailLive, runEntities, messageContext, dispatchScope],
  );
  // A placement of its own, so a read's events leave the one the window's rows keep untouched. A
  // read is of the log behind the window, where no row waits.
  const sessionId = sessionStore.sessionId;
  const placeSentMessages = useCallback(
    (events: readonly ProjectedSessionEvent[]) =>
      new SentMessagePlacement(sessionId).place(events, sentEntries, queue, false).events,
    [sessionId, sentEntries, queue],
  );
  const placed = useMemo(
    () => held.placement.place(transcript, sentEntries, queue, isTailLive),
    [held, transcript, sentEntries, queue, isTailLive],
  );
  // After the pass that found them: a send the service reported waits from then on only while its
  // queue item says so, and a send no row of the store's window reads any longer is let go.
  const { confirmed, reportedKeys, releasableKeys } = placed;
  useEffect(() => {
    if (confirmed.size > 0) {
      sentMessages.confirm(confirmed);
    }
  }, [sentMessages, confirmed]);
  useEffect(() => {
    if (reportedKeys.size > 0) {
      sentMessages.noteReported(reportedKeys);
    }
    if (releasableKeys.size > 0) {
      sentMessages.release(releasableKeys);
    }
  }, [sentMessages, reportedKeys, releasableKeys]);
  return useMemo(() => {
    const logWindow = held.derivation.derive(
      placed.events,
      runEntities,
      messageContext,
      dispatchScope,
    );
    const continuation = held.derivation.continuation;
    return {
      childLinks,
      childLinksPending,
      dispatchScope,
      logWindow,
      structureWindow: continuation?.base ?? logWindow,
      continuation,
      waitingTail: placed.waitingEvents,
      handBackLabels: placed.handBackLabels,
      waitingRowByKey: placed.waitingRowByKey,
      rowKeyByEventId: placed.rowKeyByEventId,
      runEntities,
      deriveHeldWindow,
      placeSentMessages,
      messageContext,
    };
  }, [
    placed,
    runEntities,
    held,
    deriveHeldWindow,
    placeSentMessages,
    messageContext,
    childLinks,
    childLinksPending,
    dispatchScope,
  ]);
}

const NO_CHILDREN: readonly ChildRunLink[] = [];

/** One session's derivation and the placement its log passes through first. */
interface HeldWindow {
  readonly derivation: TranscriptWindowDerivation;
  readonly dispatchScope: DispatchLaunches;
  readonly placement: SentMessagePlacement;
}

/**
 * One derivation per session store, held by the store as long as it lives and read during render,
 * so the first pass over a session already uses that session's and a navigation never carries
 * another session's rows over. It outlives the feed's mount because it carries the counts of the
 * rows the store let go from inside its window, which a feed mounted again could not count.
 */
const HELD_WINDOW = new HeldValueKey<HeldWindow>();

// Whether the store's window ends at the log's newest event, the one place waiting rows stand.
function selectIsTailLive(state: SessionStoreState): boolean {
  return state.transcriptTail.following === "live";
}
