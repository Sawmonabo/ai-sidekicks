import { useEffect } from "react";
import type { ChangeRequestLink } from "@ai-sidekicks/contracts/git/links";
import type {
  ChangeRequestIdentity,
  ChangeRequestState,
} from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import type { GitBranchContextReadResponse } from "@ai-sidekicks/contracts/git/local";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { requestIdentity } from "#renderer/lib/change-request.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import type { useRequestLinks } from "#renderer/services/daemon/session/hooks/useRequestLinks.js";
import type { HostedReview, ReviewSession } from "../review.js";
import type { useCheckoutDiff } from "./useCheckoutDiff.js";

/** Keep the selected request independent of both the branch and the order of live results. */
export function useReviewRequests(
  review: ReviewSession,
  checkout: ReturnType<typeof useCheckoutDiff>,
  context: GitBranchContextReadResponse | undefined,
  saved: ChangeRequestIdentity | undefined,
  relationships: ReturnType<typeof useRequestLinks>,
  mount: string | undefined,
): {
  readonly host: ReturnType<typeof useChangeRequests>;
  readonly hosted: HostedReview | undefined;
  readonly selected: ChangeRequestIdentity | undefined;
  readonly link: ChangeRequestLink | undefined;
  readonly retryBranch: ReturnType<typeof useChangeRequests>["retry"];
  readonly others: readonly {
    readonly identity: ChangeRequestIdentity;
    readonly state: ChangeRequestState;
  }[];
  readonly branchKind: GitBranchContextReadResponse["hostKind"];
  readonly branchUrls: ReadonlySet<string>;
  readonly mixed: boolean;
  readonly forNote: (note: ReviewNote) => ChangeRequestIdentity | undefined;
  readonly count: number;
  readonly choose: (identity: ChangeRequestIdentity) => void;
} {
  const { bridge, session, sessionId } = review;
  const { comparison, selectedRequest, showNotes } = checkout;
  const { links, refresh } = relationships;
  const branch = useChangeRequests(bridge, sessionId, mount, "summary");
  const summaries = branch.requests ?? context?.changeRequests;
  const branchKind = branch.hostKind ?? context?.hostKind;
  const matches =
    summaries?.flatMap((item) => {
      const identity = requestIdentity(branchKind, item);
      return identity ? [{ identity, state: item.state }] : [];
    }) ?? [];
  const linked = new Map(links?.map((link) => [link.request.url, link] as const));
  const branchUrls = new Set(matches.map(({ identity }) => identity.url));
  const others = matches.filter(({ identity }) => !linked.has(identity.url));
  const newest = matches.find((item) => item.state === "open") ?? matches[0];
  const showing = comparison?.scope === "changeRequest";
  const identities = new Map(matches.map(({ identity }) => [identity.url, identity] as const));
  for (const { request } of linked.values()) identities.set(request.url, request);
  if (saved) identities.set(saved.url, saved);
  if (selectedRequest) identities.set(selectedRequest.url, selectedRequest);
  const identify = (url: string | undefined, number: number | undefined) => {
    const candidate = url && identities.get(url);
    return candidate && candidate.number === number ? candidate : undefined;
  };
  const displayed = showing
    ? identify(comparison.requestUrl, comparison.changeRequestNumber)
    : undefined;
  const initial = showing
    ? displayed
    : (selectedRequest ?? links?.[0]?.request ?? newest?.identity);
  const { value: picked, publish: pick } = useSubjectScopedState(
    session,
    showNotes ? "notes" : undefined,
    () => (showNotes ? initial : undefined),
  );
  useEffect(() => {
    if (showNotes && !picked && initial) pick(initial);
  }, [showNotes, picked, initial, pick]);
  const selected = showNotes ? (picked ?? initial) : initial;
  const host = useChangeRequests(
    bridge,
    sessionId,
    mount && (showing || showNotes) ? selected : undefined,
    "full",
  );
  // The daemon also emits the current frame after a watch or cleanup transition.
  useEffect(() => {
    if (branch.requests || host.requests) refresh();
  }, [branch.requests, host.requests, refresh]);
  const request = host.detail;
  const currentBranch = !!selected && branchUrls.has(selected.url) && !branch.failed;
  const link = selected && linked.get(selected.url);
  const hosted: HostedReview | undefined = request &&
    selected && {
      ...review,
      request,
      identity: selected,
      currentBranch,
      writable: review.canEdit && !!host.readAt && !host.failed && (currentBranch || !!link),
    };
  return {
    host,
    hosted,
    selected,
    link,
    retryBranch: branch.retry,
    others,
    branchKind,
    branchUrls,
    mixed:
      links?.some((item) => item.request.hostKind !== selected?.hostKind) ||
      others.some((item) => item.identity.hostKind !== selected?.hostKind),
    forNote: ({ comparison: anchor }: ReviewNote) =>
      "headCommitId" in anchor ? identify(anchor.requestUrl, anchor.requestNumber) : undefined,
    count: linked.size + others.length,
    choose: (identity: ChangeRequestIdentity) => {
      if (showNotes) pick(identity);
      else checkout.openRequest(identity);
    },
  };
}
