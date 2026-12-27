import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  useSyncExternalStore,
} from "react";
import type {
  ApprovalProjectionRow,
  ApprovalResolveRequest,
} from "@ai-sidekicks/contracts/approval";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { useDismissCompletionOnCard } from "#renderer/hooks/useComposerControls.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { agentNameOf, findSessionLead } from "#renderer/store/agents/list.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { sessionWorktreeName } from "#renderer/store/projects/list.js";
import type { ApprovalCommandInput } from "../contributions/commands.js";
import type { ApprovalPlace } from "../summary.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { prefersReducedMotion } from "#renderer/lib/reduced-motion.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import { ApprovalLocation, ApprovalSession } from "#renderer/store/session/approval.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { approvalAnswersFor, type ApprovalDraft } from "../answers.js";
import { useApprovalCommands } from "../hooks/useApprovalCommands.js";
import { usePendingApprovals } from "../hooks/usePendingApprovals.js";
import { useTerminalChoice, type TerminalChoice } from "../hooks/useTerminalChoice.js";
import { useApprovalArrivalAnnouncement } from "../hooks/useApprovalArrivalAnnouncement.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { QuestionHeader } from "../../question-card/QuestionHeader.js";
import { ApprovalCard, type ComposerAnswer } from "./ApprovalCard.js";

const NO_APPROVALS: readonly ApprovalProjectionRow[] = [];

interface ApprovalReading extends ApprovalCommandInput {
  readonly terminal: TerminalChoice | undefined;
  readonly count: number;
  readonly composer: React.RefObject<ComposerAnswer | null>;
  readonly draftFor: (id: string) => ApprovalDraft;
  readonly takeArrival: (id: string) => boolean;
  readonly refusal: Refusal | undefined;
  readonly retry: (() => void) | undefined;
  readonly refresh: () => void;
  readonly place: ApprovalPlace | undefined;
  readonly requester: (record: ApprovalProjectionRow, includeLead?: boolean) => string | undefined;
}

const Approvals = createContext<ApprovalReading | undefined>(undefined);

/** One read and one resolution per ask, shared by the session and every open child. */
export function ApprovalProvider(props: {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly sessionStore: SessionStore | undefined;
  readonly sessionId: SessionId | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { bridge, frameStore, sessionStore, sessionId } = props;
  const agents = useSessionAgentList(agentListFeedFor(bridge), sessionId);
  const lead = findSessionLead(agents);
  const { session, project } = useSessionProject(
    sessionDirectoryFeedFor(bridge),
    projectListFeedFor(bridge),
    sessionId,
  );
  const worktree = sessionWorktreeName(session, project);
  const place: ApprovalPlace | undefined =
    session?.shape === "chat"
      ? { kind: "chatWorkspace" }
      : worktree === undefined
        ? undefined
        : { kind: "worktree", name: worktree };
  const requester = (record: ApprovalProjectionRow, includeLead = false): string | undefined =>
    record.holder.kind === "wait"
      ? "the " + record.requestedBy + " run"
      : !includeLead && record.requestedBy === lead?.agentId
        ? undefined
        : agentNameOf(agents, heldIdAsWireId<AgentId>(record.requestedBy));
  const list = usePendingApprovals(bridge, sessionStore, sessionId);
  const read = list?.read;
  const state = read?.state;
  const answers = useMemo(() => approvalAnswersFor(sessionStore), [sessionStore]);
  const projection = useSyncExternalStore(answers.subscribeToProjection, answers.projection);
  const { resolvingApprovalIds, resolveRefusalByApprovalId, settled } = useSyncExternalStore(
    answers.subscribe,
    answers.snapshot,
  );
  const pending = useMemo(
    () =>
      state?.kind === "loaded"
        ? state.value.filter(({ id }) => !settled.has(id) && answers.isPending(id, projection))
        : NO_APPROVALS,
    [answers, projection, state, settled],
  );
  const first = pending[0];
  const composer = useRef<ComposerAnswer>(null);
  const location = useMemo(
    () =>
      first?.holder.kind !== "run"
        ? undefined
        : {
            runId: first.holder.runId,
            reveal: () => {
              const target = composer.current;
              if (!target || target.id !== first.id) return;
              const { card } = target;
              if (card.parentElement) revealInColumn(card.parentElement, card, "row-reveal");
              const view = card.ownerDocument.defaultView;
              if (!view || prefersReducedMotion(view)) return;
              card.animate([{ backgroundColor: "var(--meridian-amber-ground)", offset: 0 }], {
                duration: 900,
              });
            },
          },
    [first],
  );
  const resolve = useCallback(
    (request: ApprovalResolveRequest, origin: "card" | "command") => {
      if (
        sessionId === undefined ||
        read === undefined ||
        read.isDisposed ||
        read.state.kind !== "loaded" ||
        read.state.value.find(
          ({ id }) => answers.isPending(id) && !answers.snapshot().settled.has(id),
        )?.id !== request.approvalRequestId
      )
        return;
      return answers.resolve(request, bridge, frameStore, sessionId, origin);
    },
    [answers, bridge, frameStore, read, sessionId],
  );
  const failure = state?.kind === "failed" && state.retryStanding === "spent" ? state : undefined;
  const terminal = useTerminalChoice(bridge, sessionId, first);
  const reading: ApprovalReading = {
    terminal,
    pending: pending.slice(0, 1),
    count: pending.length,
    composer,
    takeArrival: answers.takeArrival,
    draftFor: answers.draftFor,
    resolvingApprovalIds,
    resolveRefusalByApprovalId,
    resolve: (request) => {
      void resolve(request, "card");
    },
    place,
    requester,
    refusal: failure?.refusal,
    refresh: () => read?.refresh("terminal-event"),
    retry: list?.retry,
  };
  useApprovalCommands({
    ...reading,
    sessionId,
    ...(list && { holdFailure: list.holdFailure }),
    resolve: (request) => resolve(request, "command"),
    pending: reading.pending.filter(
      ({ holder }) => holder.kind !== "wait" || holder.nodeId !== undefined,
    ),
  });
  return (
    <Approvals value={read === undefined ? undefined : reading}>
      <ApprovalSession value={sessionStore}>
        <ApprovalLocation value={location}>{props.children}</ApprovalLocation>
      </ApprovalSession>
    </Approvals>
  );
}

/** Another approval card takes the place of the last workflow receipt. */
export function useHasPendingApprovals(): boolean {
  return (useContext(Approvals)?.pending.length ?? 0) > 0;
}

/** A child's own asks, or all asks in the lead composer, including workflow gates. */
export function PendingApprovals(props: {
  readonly runId?: RunId;
  readonly mayFocus?: (() => boolean) | undefined;
}): React.JSX.Element | null {
  const reading = useContext(Approvals);
  const pending = reading?.pending ?? NO_APPROVALS;
  useDismissCompletionOnCard(props.runId === undefined ? pending[0]?.id : undefined);
  const cardRoot = useRef<HTMLDivElement>(null);
  useApprovalArrivalAnnouncement(
    props.runId === undefined ? pending : NO_APPROVALS,
    cardRoot,
    reading?.takeArrival,
    (record) => reading?.requester(record, true),
    props.mayFocus,
  );
  if (reading === undefined) return null;
  const {
    refusal,
    refresh,
    retry,
    place,
    requester,
    resolvingApprovalIds,
    resolveRefusalByApprovalId,
    resolve,
  } = reading;
  const WorkflowSession = workflowSession.renderer();
  const record = pending[0];
  if (
    props.runId !== undefined &&
    (record?.holder.kind !== "run" || record.holder.runId !== props.runId)
  )
    return null;
  if (!record && refusal === undefined) return null;
  const position =
    reading.count > 1 ? `${formatCount(1)} of ${formatCount(reading.count)}` : undefined;
  return (
    <div ref={cardRoot} className="meridian-pending-approvals">
      {refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          detail={refusedActWords("load approvals", refusal)}
          attempt={refusal}
          isQuiet
          isStanding={props.runId !== undefined}
          onTryAgain={retry}
        />
      )}
      {!record ? null : record.holder.kind === "wait" &&
        record.holder.nodeId === undefined &&
        WorkflowSession !== undefined ? (
        <section key={record.id} className="meridian-composer-prompt meridian-input-ask">
          <QuestionHeader header={record.requestedBy}>
            {position && <span className="meridian-composer-prompt__page">{position}</span>}
          </QuestionHeader>
          <WorkflowSession
            question={{
              kind: "chain",
              workflowRunId: record.holder.workflowRunId,
              onAnswered: refresh,
            }}
          />
        </section>
      ) : (
        <ApprovalCard
          key={record.id}
          record={record}
          draft={reading.draftFor(record.id)}
          position={position}
          place={place}
          terminal={reading.terminal}
          askedBy={requester(record, record.terminal !== undefined)}
          isResolving={resolvingApprovalIds.has(record.id)}
          {...(props.runId === undefined
            ? { ref: reading.composer }
            : { mirror: reading.composer })}
          refusal={resolveRefusalByApprovalId.get(record.id)}
          onResolve={resolve}
        />
      )}
    </div>
  );
}
