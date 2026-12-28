import { useMemo } from "react";
import type { GitChangeRequestProjectsResponse } from "@ai-sidekicks/contracts/git/links";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { reviewMountId } from "#renderer/services/daemon/session/review-opening.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { canUseProjectFolder, projectLists } from "#renderer/store/projects/list.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { canEditSession, canOpenSession } from "#renderer/store/session/directory/state.js";
import type { HostedReview, ReviewSession } from "../review.js";

/** Linked sessions are local. Only suggestions and new drafts need a verified head. */
export interface LinkedReview extends ReviewSession {
  readonly identity: HostedReview["identity"];
  readonly request: HostedReview["request"] | undefined;
  readonly revision: object | undefined;
}

/** Only an expanded disclosure asks for the reverse projection and local checkout facts. */
export function useLinkedSessions({
  bridge,
  session,
  sessionId,
  identity,
  request,
  revision,
}: LinkedReview): {
  readonly clock: ReturnType<typeof useClock>;
  readonly refresh: () => void;
  readonly retry: (() => void) | undefined;
  readonly retryProjects: (() => void) | undefined;
  readonly listFailure: boolean;
  readonly waiting: boolean;
  readonly projectFailure: boolean;
  readonly waitingForProjects: boolean;
  readonly linked: readonly SessionChoice[];
  readonly branch: readonly SessionChoice[];
  readonly choices: readonly SessionChoice[];
  readonly targets: readonly { readonly project: MountedProject; readonly atHead: boolean }[];
} {
  const clock = useClock();
  const { directory, recheckDirectory } = useAttention();
  const feed = projectListFeedFor(bridge);
  const projects = useProjectList(feed);
  const links = useDaemonRead(
    (signal) => callDaemon(bridge, "git.changeRequest.sessions", { request: identity }, { signal }),
    revision,
    { subject: session, key: identity.url },
  );
  const available = useMemo(
    () =>
      projects.status === "served"
        ? projects.projects.filter(
            (project): project is MountedProject =>
              project.vcsType === "git" && !!project.repoMountId && canUseProjectFolder(project),
          )
        : [],
    [projects],
  );
  const headRepository = request?.headRepository;
  const headCommitId = request?.headCommitId;
  const headBranch = request?.headBranch;
  const key = structuralKey([
    identity.url,
    headRepository ?? "",
    headCommitId ?? "",
    ...available.map((project) => project.repoMountId),
  ]);
  const { read, state } = useWindowTriggeredRead<GitChangeRequestProjectsResponse>(
    bridge.transportReconnect,
    session,
    key,
    () =>
      !request || !available.length
        ? undefined
        : new PushDrivenRead({
            clock,
            origin: "request-projects",
            shouldRetryFailedReads: true,
            subscribe: () => () => undefined,
            read: async (signal) =>
              unwrapDaemonReply(
                await callDaemon(
                  bridge,
                  "git.changeRequest.projects",
                  {
                    request: identity,
                    ...(headRepository && { headRepository }),
                  },
                  { signal },
                ),
              ),
          }),
  );
  const result = links.reply?.status === "served" ? links.reply.value : undefined;
  const selection = result && "sessionIds" in result ? result.sessionIds : undefined;
  const matches = state.kind === "loaded" ? state.value.projects : undefined;
  const rows = useMemo(() => {
    const linked = new Set(selection);
    const byProject = new Map(available.map((project) => [project.projectId, project]));
    const byMount = new Map(matches?.map((match) => [match.repoMountId, match]));
    const sessions = directory.status === "served" ? directory.sessions : [];
    const listing = sessions.filter(canOpenSession).map((row) => {
      const project = row.shape === "project" ? byProject.get(row.projectId) : undefined;
      const mount = reviewMountId(row, project);
      const onBranch =
        !!mount &&
        row.shape === "project" &&
        !!headBranch &&
        row.branch === headBranch &&
        !!byMount.get(mount)?.isSource;
      return {
        row,
        project,
        onBranch,
        linked: linked.has(row.sessionId),
        eligible:
          row.sessionId !== sessionId &&
          !!mount &&
          canEditSession(row) &&
          !linked.has(row.sessionId),
      };
    });
    const targets = available.flatMap((project) => {
      const match = byMount.get(project.repoMountId);
      return headCommitId && match && match.isTarget
        ? [{ project, atHead: match.checkoutHead === headCommitId }]
        : [];
    });
    return {
      linked: listing.filter((item) => item.linked),
      branch: listing.filter((item) => item.onBranch && !item.linked),
      choices: listing.filter((item) => item.eligible),
      targets,
    };
  }, [selection, matches, available, directory, headBranch, headCommitId, sessionId]);
  const listFailure = links.reply?.status === "refused" || directory.status === "failed";
  const projectFailure = state.kind === "failed" || projects.status === "failed";
  return {
    ...rows,
    clock,
    refresh: links.refresh,
    listFailure,
    waiting: !selection || directory.status !== "served",
    projectFailure,
    waitingForProjects: projects.status === "reading" || (!!available.length && !matches),
    retry:
      links.reply?.status === "refused"
        ? links.retry
        : directory.status === "failed" && directory.retryStanding === "spent"
          ? recheckDirectory
          : undefined,
    retryProjects:
      projects.status === "failed" && projects.retryStanding === "spent"
        ? () => projectLists.reread(feed)
        : state.kind === "failed" && state.retryStanding === "spent"
          ? () => read?.refresh("user-request")
          : undefined,
  };
}

type MountedProject = ProjectListEntry & { readonly repoMountId: RepoMountId };

interface SessionChoice {
  readonly row: SessionListEntry;
  readonly project: MountedProject | undefined;
  readonly onBranch: boolean;
  readonly linked: boolean;
}
