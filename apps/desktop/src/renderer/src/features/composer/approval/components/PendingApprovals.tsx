import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";
import type {
  ApprovalListResponse,
  ApprovalProjectionRow,
  ApprovalRequestId,
  ApprovalResolveRequest,
} from "@ai-sidekicks/contracts/approval";
import type { RunId } from "@ai-sidekicks/contracts/run/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { AgentId } from "@ai-sidekicks/contracts/agent/definition";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { agentNameOf, findSessionLead } from "#renderer/store/agents/list.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import type { ApprovalCommandInput } from "../contributions/commands.js";
import type { ApprovalPlace } from "../summary.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useApprovalCommands } from "../hooks/useApprovalCommands.js";
import { useApprovalArrivalAnnouncement } from "../hooks/useApprovalArrivalAnnouncement.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { QuestionHeader } from "../../question-card/QuestionHeader.js";
import { ApprovalCard } from "./ApprovalCard.js";

const NO_APPROVALS: readonly ApprovalProjectionRow[] = [];

interface ApprovalReading extends ApprovalCommandInput {
  readonly refusal: Refusal | undefined;
  readonly retry: () => void;
  readonly place: ApprovalPlace | undefined;
  readonly requester: (record: ApprovalProjectionRow) => string | undefined;
}

const Approvals = createContext<ApprovalReading | undefined>(undefined);

/** One read and one resolution per ask, shared by the session and every open child. */
export function ApprovalProvider(props: {
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore | undefined;
  readonly sessionId: SessionId | undefined;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { bridge, sessionStore, sessionId } = props;
  const agents = useSessionAgentList(agentListFeedFor(bridge), sessionId);
  const lead = findSessionLead(agents);
  const { session, project } = useSessionProject(
    sessionDirectoryFeedFor(bridge),
    projectListFeedFor(bridge),
    sessionId,
  );
  const branch = session?.shape === "project" ? (session.branch ?? project?.name) : undefined;
  const place: ApprovalPlace | undefined =
    session?.shape === "chat"
      ? { kind: "chatWorkspace" }
      : branch === undefined
        ? undefined
        : { kind: "worktree", name: branch };
  const requester = (record: ApprovalProjectionRow): string | undefined =>
    record.holder.kind === "wait"
      ? "the " + record.requestedBy + " run"
      : record.requestedBy === lead?.agentId
        ? undefined
        : agentNameOf(agents, heldIdAsWireId<AgentId>(record.requestedBy));
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    sessionStore ?? bridge,
    sessionId,
    () => {
      if (sessionStore === undefined || sessionId === undefined) return undefined;
      return new PushDrivenRead<readonly ApprovalProjectionRow[]>({
        clock,
        origin: "pending-approvals",
        shouldRetryFailedReads: true,
        read: async (signal) => {
          let afterCursor: ApprovalRequestId | undefined;
          const pending: ApprovalProjectionRow[] = [];
          do {
            const page: ApprovalListResponse = unwrapDaemonReply(
              await callDaemon(
                bridge,
                "approval.list",
                {
                  sessionId,
                  state: "pending",
                  ...(afterCursor === undefined ? {} : { afterCursor }),
                },
                { signal },
              ),
            );
            pending.push(...page.approvals);
            afterCursor = page.nextCursor;
          } while (afterCursor !== undefined);
          return pending;
        },
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            sessionStore,
            ["approval.requested", "approval.approved", "approval.rejected", "approval.canceled"],
            refresh,
          ),
      });
    },
  );
  const pending = state.kind === "loaded" ? state.value : NO_APPROVALS;
  const resolving = useRef(new Set<string>());
  const [resolvingApprovalIds, setResolving] = useState<ReadonlySet<string>>(new Set());
  const [resolveRefusalByApprovalId, setRefusals] = useState<ReadonlyMap<string, Refusal>>(
    new Map(),
  );
  useEffect(() => {
    if (state.kind !== "loaded") return;
    const ids = new Set<string>(pending.map((ask) => ask.id));
    const held = resolving.current;
    for (const id of held) {
      if (!ids.has(id)) held.delete(id);
    }
    setResolving((current) => (current.size === held.size ? current : new Set(held)));
    setRefusals((current) => {
      const stillOpen = new Map([...current].filter(([id]) => ids.has(id)));
      return stillOpen.size === current.size ? current : stillOpen;
    });
  }, [pending, state.kind]);
  const resolve = useCallback(
    (request: ApprovalResolveRequest) => {
      const id = request.approvalRequestId;
      if (resolving.current.has(id)) return;
      resolving.current.add(id);
      setRefusals((current) => {
        if (!current.has(id)) return current;
        const next = new Map(current);
        next.delete(id);
        return next;
      });
      setResolving(new Set(resolving.current));
      void callDaemon(bridge, "approval.resolve", request).then((reply) => {
        if (reply.status === "served") {
          read?.refresh("terminal-event");
        } else {
          resolving.current.delete(id);
          setResolving(new Set(resolving.current));
          setRefusals((current) => new Map(current).set(id, reply.refusal));
        }
      });
    },
    [bridge, read],
  );
  const reading: ApprovalReading = {
    pending,
    resolvingApprovalIds,
    resolveRefusalByApprovalId,
    resolve,
    place,
    requester,
    refusal: state.kind === "failed" ? state.refusal : undefined,
    retry: () => read?.refresh("user-request"),
  };
  useApprovalCommands({
    ...reading,
    pending: pending.filter(({ holder }) => holder.kind !== "wait" || holder.nodeId !== undefined),
  });
  return <Approvals value={read === undefined ? undefined : reading}>{props.children}</Approvals>;
}

/** Another approval card takes the place of the last workflow receipt. */
export function useHasPendingApprovals(): boolean {
  return (useContext(Approvals)?.pending.length ?? 0) > 0;
}

/** A child's own asks, or all asks in the lead composer, including workflow gates. */
export function PendingApprovals(props: { readonly runId?: RunId }): React.JSX.Element | null {
  const reading = useContext(Approvals);
  const pending = reading?.pending ?? NO_APPROVALS;
  const cardRoot = useRef<HTMLDivElement>(null);
  const announcement = useApprovalArrivalAnnouncement(
    props.runId === undefined ? pending : NO_APPROVALS,
    cardRoot,
  );
  const announce = useAnnounce();
  useEffect(() => {
    if (announcement.length > 0) announce(announcement);
  }, [announcement, announce]);
  if (reading === undefined) return null;
  const {
    refusal,
    retry,
    place,
    requester,
    resolvingApprovalIds,
    resolveRefusalByApprovalId,
    resolve,
  } = reading;
  const WorkflowSession = workflowSession.renderer();
  const shown =
    props.runId === undefined
      ? pending
      : pending.filter(
          (record) => record.holder.kind === "run" && record.holder.runId === props.runId,
        );
  if (shown.length === 0 && refusal === undefined) return null;
  return (
    <div ref={cardRoot} className="meridian-pending-approvals">
      {refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          detail="Couldn't load approvals"
          attempt={refusal}
          onTryAgain={retry}
        />
      )}
      {shown.map((record, index) =>
        record.holder.kind === "wait" &&
        record.holder.nodeId === undefined &&
        WorkflowSession !== undefined ? (
          <section key={record.id} className="meridian-composer-prompt meridian-input-ask">
            <QuestionHeader header={record.requestedBy} />
            <WorkflowSession
              question={{
                kind: "chain",
                workflowRunId: record.holder.workflowRunId,
                onAnswered: retry,
              }}
            />
          </section>
        ) : (
          <ApprovalCard
            key={record.id}
            record={record}
            position={
              shown.length > 1
                ? `${formatCount(index + 1)} of ${formatCount(shown.length)}`
                : undefined
            }
            place={place}
            askedBy={requester(record)}
            isResolving={resolvingApprovalIds.has(record.id)}
            refusal={resolveRefusalByApprovalId.get(record.id)}
            onResolve={resolve}
          />
        ),
      )}
    </div>
  );
}
