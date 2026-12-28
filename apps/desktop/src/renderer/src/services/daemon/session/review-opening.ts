import type {
  GitBranchContextReadResponse,
  GitDiffReadRequest,
} from "@ai-sidekicks/contracts/git/local";
import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { ChangeRequestLink } from "@ai-sidekicks/contracts/git/links";
import { requestIdentity } from "#renderer/lib/change-request.js";
import type { ProjectBranchListResponse } from "@ai-sidekicks/contracts/repo/git-reads";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { isSingleNameIdentifierShaped } from "#renderer/lib/identifier-grammar.js";
import { isReadAbandoned, settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import { wideHashOf } from "#renderer/lib/text/hash.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import type { Clock } from "#renderer/lib/clock.js";
import { hasWorkingChanges } from "./working-changes.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { comparisonRequestKey, readComparison, requestComparison } from "./comparison.js";
import type { CheckoutComparison, ReviewComparison } from "#renderer/store/review-comparison.js";
import type { ServedDaemonCall } from "#shared/preload-api.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import {
  canUseProjectFolder,
  projectLists,
  projectOfSession,
} from "#renderer/store/projects/list.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { listedSessionOf } from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { projectListFeedFor } from "../project-list.js";
import { callDaemon } from "../reply.js";
import { sessionDirectoryFeedFor } from "./list-feed.js";

/** The per-session record containing Review positions and the last comparison. */
export const REVIEW_RECORD = "review";

/** A persisted identifier for a comparison or path, derived from its hash. */
export function isReviewKey(value: string): boolean {
  return isSingleNameIdentifierShaped(value) && value.includes(":");
}

/** Only the stored scope and identifiers are needed before mounting Review. */
export function reviewOpening(entry: unknown): Record<string, string | number> {
  if (!isWireRecord(entry)) return {};
  const { scope, base, request, requestKey } = entry;
  return {
    ...(scope === "changes" || scope === "branch" || scope === "changeRequest" ? { scope } : {}),
    ...(typeof base === "string" && isReviewKey(base) && { base }),
    ...(typeof requestKey === "string" && isReviewKey(requestKey) && { requestKey }),
    ...(typeof request === "number" && Number.isSafeInteger(request) && { request }),
  };
}

/** Branch and hosted comparisons are available only on this session's usable Git mount. */
export function reviewMountId(
  entry: SessionListEntry | undefined,
  project: ProjectListEntry | undefined,
): RepoMountId | undefined {
  return entry?.shape === "project" &&
    entry.workflowDefinitionId === undefined &&
    project?.vcsType === "git" &&
    canUseProjectFolder(project)
    ? (project.repoMountId ?? undefined)
    : undefined;
}

/** The same fallback selects the comparison for both the subject check and the pane. */
export function resolveReviewOpening(
  sessionId: SessionId,
  opening: Readonly<Record<string, unknown>> | undefined,
  repoMountId: RepoMountId | undefined,
  listing: ProjectBranchListResponse | undefined,
  context: GitBranchContextReadResponse | undefined,
  links: readonly ChangeRequestLink[] | undefined,
  picked?: string,
): {
  readonly comparison: CheckoutComparison;
  readonly restoredBase: string | undefined;
  readonly request: ChangeRequestIdentity | undefined;
  readonly missingHost: boolean | undefined;
} {
  const scope = opening?.["scope"];
  const saved = opening?.["base"];
  const preferred =
    picked ??
    (saved ? listing?.branches.find((item) => wideHashOf([item.name]) === saved)?.name : undefined);
  const restoredBase = reviewBase(listing, context?.headBranch, preferred);
  const requestKey = opening?.["requestKey"];
  const matches = (item: { number: number; url?: string }) =>
    item.number === opening?.["request"] &&
    item.url !== undefined &&
    wideHashOf([item.url]) === requestKey;
  const request =
    links?.find((link) => matches(link.request))?.request ??
    requestIdentity(context?.hostKind, context?.changeRequests.find(matches));
  const comparison: CheckoutComparison =
    scope === "branch" && repoMountId && restoredBase
      ? { scope, sessionId, base: restoredBase }
      : scope === "changeRequest" && request
        ? requestComparison(sessionId, request)
        : { scope: "changes", sessionId };
  return {
    comparison,
    restoredBase,
    request,
    missingHost:
      scope === "changeRequest" &&
      context?.hasRemote &&
      context.headBranch !== "HEAD" &&
      !context.hostKind &&
      !request,
  };
}

/** Give the opening read to its matching pane once. A new connection needs a fresh read. */
export function restoredComparison(
  connection: symbol,
  request: GitDiffReadRequest,
  response: ServedDaemonCall<ReviewComparison>,
): RestoredReview | false {
  if (!response.value.fileCount) {
    response.value.release();
    return false;
  }
  let held: typeof response | undefined = response;
  return {
    keepGit: () => held?.value.transfer(),
    releaseGit: () => {
      held?.value.release();
      held = undefined;
    },
    takeGit: (current, comparison) => {
      const reply = held;
      held = undefined;
      if (
        current === connection &&
        !reply?.value.lost.aborted &&
        comparisonRequestKey(request) === comparisonRequestKey(comparison)
      )
        return reply;
      reply?.value.release();
      return undefined;
    },
  };
}

/** Check the exact saved comparison before opening Review. A failed read stays undecided. */
export async function hasReviewChanges(
  bridge: PlatformBridge,
  store: UiStateStore,
  sessionId: SessionId,
  signal: AbortSignal,
  clock: Clock,
): Promise<boolean | RestoredReview | undefined> {
  const connection = bridge.transportReconnect.connection;
  await pendingSaves.beforeLayoutRead(sessionId);
  const outcome = await store.readOutcome(sessionId, REVIEW_RECORD);
  if (isReadAbandoned(signal) || outcome.outcome === "failed") return;
  const raw = outcome.outcome === "present" ? outcome.record.value : undefined;
  const opening = reviewOpening(isWireRecord(raw) ? raw["opening"] : undefined);
  let verified: RestoredReview | undefined;
  const scope = opening["scope"];
  if (scope === "branch" || scope === "changeRequest") {
    const repoMountId = await readMount(bridge, sessionId, signal);
    if (isReadAbandoned(signal)) return;
    const [branches, context, links] = await Promise.all([
      scope === "branch" && repoMountId
        ? callDaemon(bridge, "project.branch.list", { repoMountId }, { signal })
        : undefined,
      repoMountId
        ? callDaemon(bridge, "git.branchContext.read", { sessionId }, { signal })
        : undefined,
      scope === "changeRequest" && repoMountId
        ? callDaemon(bridge, "git.changeRequest.links", { sessionId }, { signal })
        : undefined,
    ]);
    if (branches?.status === "refused") return;
    const { comparison, missingHost } = resolveReviewOpening(
      sessionId,
      opening,
      repoMountId,
      branches?.value,
      context?.status === "served" ? context.value : undefined,
      links?.status === "served" ? links.value.links : undefined,
    );
    if (
      missingHost ||
      (comparison.scope !== "changeRequest" &&
        (context?.status === "refused" || links?.status === "refused"))
    )
      return;
    if (repoMountId) {
      verified = {
        repoMountId,
        ...(branches && { takeBranches: takeOpeningRead(connection, repoMountId, branches.value) }),
        ...(links?.status === "served" && {
          takeLinks: takeOpeningRead(connection, sessionId, links.value),
        }),
        ...(context?.status === "served" && {
          takeContext: takeOpeningRead(connection, sessionId, context.value),
        }),
      };
    }
    if (comparison.scope !== "changes") {
      const diff = await readComparison(bridge, comparison, signal);
      // Another repository may have a discussion but no local files.
      if (diff.status === "refused")
        return comparison.scope === "changeRequest" && !isReadAbandoned(signal)
          ? verified
          : undefined;
      if (comparison.scope === "changeRequest" && !diff.value.fileCount) {
        diff.value.release();
        return verified ?? true;
      }
      const restored = restoredComparison(connection, comparison, diff);
      return restored && { ...verified, ...restored };
    }
  }
  const changed = await hasWorkingChanges(bridge, sessionId, clock, signal);
  return changed && (verified ?? true);
}

// Keep the daemon's order when no conventional base remains besides the session head.
function reviewBase(
  listing: ProjectBranchListResponse | undefined,
  head: string | undefined,
  preferred: string | undefined,
): string | undefined {
  if (!listing || !head) return;
  const { branches, defaultBranch } = listing;
  for (const name of [preferred, defaultBranch, "main", "master"]) {
    if (name && name !== head && branches.some((branch) => branch.name === name)) return name;
  }
  return branches.find((branch) => branch.name !== head)?.name;
}

function takeOpeningRead<T>(connection: symbol, subject: string, value: T) {
  let held: T | undefined = value;
  return (current: symbol, key: string): T | undefined => {
    const reply = held;
    held = undefined;
    return connection === current && subject === key ? reply : undefined;
  };
}

async function readMount(
  bridge: PlatformBridge,
  sessionId: SessionId,
  signal: AbortSignal,
): Promise<RepoMountId | undefined> {
  const directory = sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge));
  const session = listedSessionOf(directory, sessionId);
  if (session?.shape !== "project" || session.workflowDefinitionId !== undefined) return;
  const feed = projectListFeedFor(bridge);
  const ready = Promise.withResolvers<RepoMountId | undefined>();
  const read = (): void => {
    const projects = projectLists.stateOf(feed);
    if (projects.status !== "served" || projects.isCurrent?.() === false) return;
    ready.resolve(reviewMountId(session, projectOfSession(projects, session)));
  };
  const stop = projectLists.watch(feed, read);
  try {
    read();
    const result = await settleUnlessAbandoned(ready.promise, signal);
    return result.status === "settled" ? result.value : undefined;
  } finally {
    stop();
  }
}
