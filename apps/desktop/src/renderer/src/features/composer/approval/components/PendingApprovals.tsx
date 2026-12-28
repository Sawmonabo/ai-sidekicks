import {
  createContext,
  useCallback,
  useContext,
  useLayoutEffect,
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
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { AnsweredOn } from "#renderer/components/AnsweredOn/AnsweredOn.js";
import { AnswerAccess, type CardAccess } from "#renderer/services/daemon/answers/reading.js";
import { useCardReading } from "#renderer/services/daemon/answers/hooks/useCardReading.js";
import { AnsweringCard } from "#renderer/services/daemon/answers/press.js";
import { ComposerAnswers } from "../../card-answers.js";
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
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { approvalAnswersFor, type ApprovalDraft } from "../answers.js";
import { useApprovalCommands } from "../hooks/useApprovalCommands.js";
import { usePendingApprovals } from "../hooks/usePendingApprovals.js";
import { useTerminalChoice, type TerminalChoice } from "../hooks/useTerminalChoice.js";
import { useApprovalArrivalAnnouncement } from "../hooks/useApprovalArrivalAnnouncement.js";
import type { DetachedApprovalTarget } from "#renderer/registries/composer/registry.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { QuestionHeader } from "../../question-card/QuestionHeader.js";
import { ApprovalCard, type ComposerAnswer } from "./ApprovalCard.js";

const NO_APPROVALS: readonly ApprovalProjectionRow[] = [];

interface ApprovalReading extends ApprovalCommandInput {
  readonly access: CardAccess;
  readonly detached: boolean;
  readonly terminal: TerminalChoice | undefined;
  readonly count: number;
  readonly waiting: readonly ApprovalProjectionRow[];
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
  readonly detachedChild?: DetachedApprovalTarget;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { bridge, frameStore, sessionStore, sessionId, detachedChild } = props;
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
  const { state, access } = useCardReading(bridge, frameStore, read);
  const answers = useMemo(() => approvalAnswersFor(sessionStore), [sessionStore]);
  const screen = answers.cards.inWindow(frameStore);
  const receipts = useSyncExternalStore(screen.subscribe, screen.snapshot);
  useLayoutEffect(() => answers.cards.watch(screen), [answers, screen]);
  const projection = useSyncExternalStore(answers.subscribeToProjection, answers.projection);
  const { resolvingApprovalIds, resolveRefusalByApprovalId, settled } = useSyncExternalStore(
    answers.subscribe,
    answers.snapshot,
  );
  const pending = useMemo(
    () =>
      state.kind === "loaded"
        ? state.value.filter(({ id }) => !settled.has(id) && answers.isPending(id, projection))
        : NO_APPROVALS,
    [answers, projection, state, settled],
  );
  const first = access.approvalWait ? undefined : pending[0];
  const composer = useRef<ComposerAnswer>(null);
  const revealAfterOpen = useRef<string | undefined>(undefined);
  const currentRun = first?.holder.kind === "run" ? first.holder.runId : undefined;
  const visible =
    detachedChild === undefined || (currentRun !== undefined && currentRun === detachedChild.runId);
  const location = useMemo(() => {
    if (!first || !currentRun) return undefined;
    return {
      runId: currentRun,
      reveal: () => {
        if (!visible && detachedChild) {
          revealAfterOpen.current = first.id;
          detachedChild.open(currentRun);
        } else {
          revealCard(composer.current, first.id);
        }
      },
    };
  }, [first, currentRun, visible, detachedChild]);
  useLayoutEffect(() => {
    if (visible && first && revealAfterOpen.current === first.id)
      revealCard(composer.current, first.id);
    if (visible || first?.id !== revealAfterOpen.current) revealAfterOpen.current = undefined;
  }, [visible, first]);
  const resolve = useCallback(
    (request: ApprovalResolveRequest, origin: "card" | "command") => {
      if (
        !visible ||
        sessionId === undefined ||
        read === undefined ||
        !access.current() ||
        read.state.kind !== "loaded" ||
        read.state.value.result.find(
          ({ id }) => answers.isPending(id) && !answers.snapshot().settled.has(id),
        )?.id !== request.approvalRequestId
      )
        return;
      return answers.resolve(request, bridge, frameStore, sessionId, origin);
    },
    [access, answers, bridge, frameStore, read, sessionId, visible],
  );
  const failure = state.kind === "failed" && state.retryStanding === "spent" ? state : undefined;
  const terminal = useTerminalChoice(bridge, sessionId, visible ? first : undefined);
  const reading: ApprovalReading = {
    access,
    terminal,
    detached: detachedChild !== undefined,
    pending: visible && first ? [first] : NO_APPROVALS,
    waiting: access.approvalWait ? pending : NO_APPROVALS,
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
  // A focused detached pane also targets its open session's commands. Let that session
  // contribute the answers until this window is the only one left for it.
  const { isOnScreen } = useSessionViews();
  const ownsCommands = !detachedChild || (sessionId !== undefined && !isOnScreen(sessionId));
  return (
    <Approvals value={read === undefined ? undefined : reading}>
      {ownsCommands && (
        <ApprovalCommands
          {...reading}
          pending={access.notice ? NO_APPROVALS : reading.pending}
          sessionId={sessionId}
          {...(list && { holdFailure: list.holdFailure })}
          resolve={(request) => resolve(request, "command")}
        />
      )}
      <ComposerAnswers value={{ screen, receipts }}>
        <ApprovalSession value={sessionStore}>
          <ApprovalLocation value={location}>{props.children}</ApprovalLocation>
        </ApprovalSession>
      </ComposerAnswers>
    </Approvals>
  );
}

/** A child shows only its own wait. The session also hosts workflow and child approvals. */
export function useApprovalWait(
  childRunId: string | undefined,
  waitingForApproval: boolean,
): { words: string; at: string | undefined } | undefined {
  const reading = useContext(Approvals);
  const words = reading?.access.approvalWait;
  if (!reading || !words) return undefined;
  const row = reading.waiting.find(
    ({ holder }) =>
      childRunId === undefined || (holder.kind === "run" && holder.runId === childRunId),
  );
  return row || waitingForApproval ? { words, at: row?.createdAt } : undefined;
}

/** Another approval card takes the place of the last workflow receipt. */
export function useHasPendingApprovals(): boolean {
  return (useContext(Approvals)?.pending.length ?? 0) > 0;
}

/** A child's own asks, or all asks in the lead composer, including workflow gates. */
export function PendingApprovals(props: {
  readonly runId?: RunId;
  readonly mayFocus?: (() => boolean) | undefined;
  readonly fallback?: React.ReactNode;
}): React.JSX.Element | null {
  const reading = useContext(Approvals);
  const pending = reading?.pending ?? NO_APPROVALS;
  const answers = useContext(ComposerAnswers);
  const screen = answers?.screen;
  const answer = answers?.receipts.approval;
  useDismissCompletionOnCard(props.runId === undefined ? pending[0]?.id : undefined);
  const ownsCard = props.runId === undefined || reading?.detached === true;
  const record = pending[0];
  useLayoutEffect(() => {
    if (ownsCard)
      screen?.display("approval", record ? [{ kind: "approval", id: record.id }] : [], {
        detachedRunId: props.runId,
        chainRunId:
          record?.holder.kind === "wait" && record.holder.nodeId === undefined
            ? record.holder.workflowRunId
            : undefined,
      });
  }, [ownsCard, screen, record, props.runId]);
  const cardRoot = useRef<HTMLDivElement>(null);
  useApprovalArrivalAnnouncement(
    ownsCard ? pending : NO_APPROVALS,
    cardRoot,
    reading?.takeArrival,
    (record) => reading?.requester(record, true),
    props.mayFocus,
  );
  const answeredElsewhere =
    reading &&
    ownsCard &&
    answer?.deviceId &&
    answer.detachedRunId === props.runId &&
    record?.id !== answer.card.id
      ? answer.deviceId
      : undefined;
  const deviceName = useDeviceName(answeredElsewhere);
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
  const receipt = answeredElsewhere ? (
    <AnsweredOn name={deviceName}>{props.fallback}</AnsweredOn>
  ) : null;
  if (!record && refusal === undefined) return receipt;
  if (
    props.runId !== undefined &&
    !(reading.detached && refusal && !record) &&
    (record?.holder.kind !== "run" || record.holder.runId !== props.runId)
  )
    return null;
  const position =
    reading.count > 1 ? `${formatCount(1)} of ${formatCount(reading.count)}` : undefined;
  return (
    <div ref={cardRoot} className="meridian-pending-approvals">
      {receipt}
      {refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          detail={refusedActWords("load approvals", refusal)}
          attempt={refusal}
          isQuiet
          isStanding={!ownsCard}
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
          <AnswerAccess value={reading.access}>
            <AnsweringCard value={() => screen?.press({ kind: "approval", id: record.id })}>
              <WorkflowSession
                question={{
                  kind: "chain",
                  workflowRunId: record.holder.workflowRunId,
                  onAnswered: refresh,
                }}
              />
            </AnsweringCard>
          </AnswerAccess>
        </section>
      ) : (
        <ApprovalCard
          key={record.id}
          record={record}
          unavailable={reading.access.notice}
          draft={reading.draftFor(record.id)}
          position={position}
          place={place}
          terminal={reading.terminal}
          askedBy={requester(record, record.terminal !== undefined)}
          isResolving={resolvingApprovalIds.has(record.id)}
          {...(ownsCard ? { ref: reading.composer } : { mirror: reading.composer })}
          refusal={resolveRefusalByApprovalId.get(record.id)}
          onResolve={resolve}
        />
      )}
    </div>
  );
}

function ApprovalCommands(input: ApprovalCommandInput): null {
  useApprovalCommands({
    ...input,
    pending: input.pending.filter(
      ({ holder }) => holder.kind !== "wait" || holder.nodeId !== undefined,
    ),
  });
  return null;
}

function revealCard(target: ComposerAnswer | null, id: string): void {
  if (!target || target.id !== id) return;
  const { card } = target;
  if (card.parentElement) revealInColumn(card.parentElement, card, "row-reveal");
  const view = card.ownerDocument.defaultView;
  if (!view || prefersReducedMotion(view)) return;
  card.animate([{ backgroundColor: "var(--meridian-amber-ground)", offset: 0 }], { duration: 900 });
}
