import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import type { ServedDaemonCall } from "#shared/preload-api.js";
import type { ReviewChange } from "#renderer/services/daemon/session/hooks/useBranchContext.js";
import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewNote } from "@ai-sidekicks/contracts/review-note";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import {
  comparisonRequestKey,
  requestComparison,
} from "#renderer/services/daemon/session/comparison.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import type { RestoredReview } from "#renderer/store/window/store.js";
import type {
  CheckoutComparison,
  ReviewComparison,
  ReviewCommit,
} from "#renderer/store/review-comparison.js";
import type { DiffModel, ReviewLine, ReviewFileVisit } from "../model.js";
import { ComparisonPages, type ComparisonRestore } from "../read-model.js";
import { selectAllCommits, type ReviewSession } from "../review.js";

/** Changing a host status or focus never replaces the comparison. A manual reread keeps it drawn. */
export function useCheckoutDiff(
  review: ReviewSession,
  change: ReviewChange | undefined,
  cancelPendingOpen: () => void,
  opening: CheckoutComparison | undefined,
  openingRequest: ChangeRequestIdentity | undefined,
  restoredReview: RestoredReview | undefined,
  mountChanged: boolean,
): Reading & {
  readonly isCurrent: boolean;
  readonly filePath: string | undefined;
  readonly fileVisit: number | undefined;
  readonly target: ReviewLine | undefined;
  readonly showNotes: boolean;
  readonly select: (comparison: CheckoutComparison, target?: ReviewLine) => void;
  readonly pickCommit: (commit?: ReviewCommit) => void;
  readonly retryLost: (() => void) | undefined;
  readonly openNote: (
    note: ReviewNote,
    branchBase?: string,
    request?: ChangeRequestIdentity,
  ) => void;
  readonly retry: () => void;
  readonly openNotes: () => void;
  readonly selectedRequest: ChangeRequestIdentity | undefined;
  readonly openRequest: (request: ChangeRequestIdentity) => void;
  readonly reload: (request?: ChangeRequestIdentity) => void;
} {
  const { bridge, session, sessionId } = review;
  const [selection, setSelection] = useState<Selection>();
  const [selectedRequest, setSelectedRequest] = useState<ChangeRequestIdentity>();
  const [showNotes, setShowNotes] = useState(false);
  const requests = session.composerRequests;
  const pending = useRef<{ readonly id: symbol; readonly reply: Supplied } | undefined>(undefined);
  useEffect(() => {
    function receive(): void {
      const destination = requests.takeReview();
      if (!destination) return;
      pending.current?.reply.value.release();
      pending.current = undefined;
      setShowNotes(destination === "notes");
      if (destination === "notes" || destination === "resume") return;
      if (destination === "changes") {
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes" },
          revision: (previous?.revision ?? 0) + 1,
        }));
      } else if ("request" in destination) {
        setSelectedRequest(destination.request);
        setSelection((previous) => ({
          comparison: requestComparison(sessionId, destination.request),
          revision: (previous?.revision ?? 0) + 1,
        }));
      } else {
        const { checkout, file, ...supplied } = destination;
        const id = Symbol();
        pending.current = { id, reply: supplied };
        setSelection((previous) => ({
          comparison: { sessionId, scope: "changes", ...(checkout && { checkout }) },
          revision: (previous?.revision ?? 0) + 1,
          supplied: id,
          ...(file && { file: { ...file, visit: (previous?.revision ?? 0) + 1 } }),
          ...(file?.line === undefined
            ? {}
            : { target: { path: file.path, side: "added" as const, line: file.line } }),
        }));
      }
    }
    receive();
    const stop = requests.onReview(receive);
    return () => {
      stop();
      pending.current?.reply.value.release();
      pending.current = undefined;
    };
  }, [requests, sessionId]);
  useEffect(() => {
    if (!selection && opening) {
      setSelection((previous) => previous ?? { comparison: opening, revision: 0 });
      if (opening.scope === "changeRequest")
        setSelectedRequest((previous) => previous ?? openingRequest);
    }
  }, [selection, opening, openingRequest]);
  function select(
    comparison: CheckoutComparison,
    target?: ReviewLine,
    picked?: ReviewCommit,
  ): void {
    cancelPendingOpen();
    setShowNotes(false);
    pending.current?.reply.value.release();
    pending.current = undefined;
    setSelection((previous) => {
      // A repeated request can select a new base when Git displayed a fallback.
      const changed =
        !previous ||
        selectedCommit(previous.comparison) !== selectedCommit(comparison) ||
        (comparison.scope === "branch" &&
          value.comparison?.scope === "branch" &&
          comparison.base !== value.comparison.base);
      return {
        comparison,
        ...(picked && { picked }),
        revision: (previous?.revision ?? 0) + (changed ? 1 : 0),
        ...(target && { target: { ...target } }),
      };
    });
  }
  // Only the automatic opening can adopt the saved reader. An explicit first
  // selection can arrive before the project or its branch list has resolved.
  const superseded = mountChanged || (selection?.revision ?? 0) > 0;
  useEffect(() => {
    if (superseded) restoredReview?.releaseGit?.();
  }, [superseded, restoredReview]);
  // Switching commits and reloading keep the old patch and its own anchors until success.
  const key = selection && comparisonRequestKey(selectAllCommits(selection.comparison));
  const { value: pages } = useSubjectScopedResource(session, key, () => new ComparisonPages(), {
    release: (owner) => owner.release(),
  });
  const { value } = useSubjectRead<ComparisonRestore, Reading>(
    session,
    key,
    (_key, signal): Promise<ComparisonRestore> | undefined => {
      if (!selection) return undefined;
      const previous = value.state.kind === "loaded" ? value.state.value : undefined;
      if (selection.restore && previous) {
        return pages.restore(bridge, selection.comparison, signal, previous);
      }
      const supplied =
        selection.supplied === pending.current?.id ? pending.current?.reply : undefined;
      if (supplied) pending.current = undefined;
      const saved = !superseded
        ? restoredReview?.takeGit?.(bridge.transportReconnect.connection, selection.comparison)
        : undefined;
      const displayed = previous?.catalog?.displayed;
      return pages.load(
        bridge,
        selection.comparison,
        signal,
        supplied?.value.lost.aborted ? undefined : (supplied ?? saved),
        previous,
        selection.file?.path ?? selection.target?.path,
        selection.file?.visit === displayed?.file?.visit && selection.target === displayed?.target,
        supplied && !supplied.value.lost.aborted && selection.file?.changeOnly
          ? selection.file.ordinal
          : undefined,
      );
    },
    {
      unsettled: () => ({ state: { kind: "not-loaded" } }),
      settled: (reply, previous): Reading => {
        if (reply.status === "changed")
          return { ...previous, stale: true, refreshFailed: undefined };
        if (reply.status === "refused") {
          return previous.state.kind === "loaded"
            ? { ...previous, refreshFailed: reply.refusal }
            : { state: { kind: "failed", refusal: reply.refusal } };
        }
        const model = reply.value;
        return {
          // Recheck a standalone working path but retain every unchanged patch and gap.
          state: {
            kind: "loaded",
            value: selection?.file?.changeOnly === false ? { ...model } : model,
          },
          request: selection?.comparison,
          // The checkout may have switched to the requested base while the picker
          // was open. Persist and narrow the branch the service actually compared.
          comparison:
            selection?.comparison.scope === "branch"
              ? { ...selection.comparison, base: model.baseRef }
              : selection?.comparison,
          picked: selection?.picked,
          lost: pages.lost,
          revision: selection?.revision,
          change: selection?.restore ? previous.change : change,
        };
      },
    },
    selection?.revision,
  );
  const lost = value.lost;
  const subscribe = useCallback(
    (changed: () => void) => {
      lost?.addEventListener("abort", changed);
      return () => lost?.removeEventListener("abort", changed);
    },
    [lost],
  );
  const disconnected = useSyncExternalStore(subscribe, () => lost?.aborted ?? false);
  const lostRefusal = useMemo(
    () =>
      disconnected ? refuse("review", "git.readFailed", "Couldn't reload changes") : undefined,
    [disconnected],
  );
  const reread = useCallback(() => {
    setSelection((current) => current && { ...current, revision: current.revision + 1 });
  }, []);
  const isCurrent = value.state.kind === "loaded" && value.revision === selection?.revision;
  // Pin navigation after every committed selection, including a link on a
  // comparison already on screen. A pending reload still draws that visit.
  const catalog = value.state.kind === "loaded" ? value.state.value.catalog : undefined;
  const target = isCurrent ? selection?.target : catalog?.displayed?.target;
  const file = isCurrent ? selection?.file : catalog?.displayed?.file;
  useLayoutEffect(() => {
    if (catalog && isCurrent) catalog.displayed = { file, target };
  }, [catalog, isCurrent, file, target]);
  const restore = useCallback(() => {
    // Retain the original request key even if Git resolved a different branch base.
    const comparison = value.request;
    if (!comparison) return;
    setSelection((current) =>
      current !== selection
        ? current
        : {
            comparison,
            restore: true,
            revision: (current?.revision ?? 0) + 1,
            ...(value.picked && { picked: value.picked }),
            ...(file && { file }),
            ...(target && { target }),
          },
    );
  }, [selection, value.request, value.picked, file, target]);
  useEffect(() => {
    return bridge.transportReconnect.subscribe(() => {
      if (value.state.kind === "failed") reread();
      // Empty comparisons release their reader and have no loss signal.
      else if (value.state.kind === "loaded" && !value.stale) restore();
    });
  }, [bridge, value.state.kind, value.stale, reread, restore]);
  function retry(): void {
    cancelPendingOpen();
    if (disconnected && !value.refreshFailed) restore();
    else reread();
  }
  return {
    ...value,
    refreshFailed: value.refreshFailed ?? (value.stale ? undefined : lostRefusal),
    comparison: value.comparison ?? selection?.comparison,
    isCurrent: isCurrent && !disconnected && !value.stale,
    // A removed patch must never turn a deleted path into a working-file read.
    filePath: file?.changeOnly ? catalog?.opening : file?.path,
    fileVisit: file?.visit,
    target,
    showNotes,
    select,
    pickCommit: (commit) => {
      const shown = value.comparison;
      if (!shown) return;
      const whole = selectAllCommits(shown);
      if (whole.scope === "changes") return;
      const next = commit ? { ...whole, commitId: commit.commitId } : whole;
      // The picker still describes the displayed patch while another choice loads.
      if (selection && comparisonRequestKey(selection.comparison) === comparisonRequestKey(next)) {
        if (value.refreshFailed || disconnected) retry();
        return;
      }
      select(next, undefined, commit);
    },
    openNotes: () => {
      cancelPendingOpen();
      setShowNotes(true);
    },
    retry,
    retryLost: disconnected && !value.stale ? retry : undefined,
    selectedRequest,
    openRequest: (request) => {
      setSelectedRequest(request);
      select(requestComparison(sessionId, request));
    },
    reload: (request) => {
      cancelPendingOpen();
      if (request) setSelectedRequest(request);
      setShowNotes(false);
      setSelection((previous) =>
        previous
          ? {
              comparison:
                request === undefined
                  ? selectAllCommits(previous.comparison)
                  : requestComparison(sessionId, request),
              revision: previous.revision + 1,
              ...(request === undefined &&
                selectedCommit(previous.comparison) === undefined && {
                  ...(previous.file && { file: previous.file }),
                  ...(previous.target && { target: previous.target }),
                }),
            }
          : request
            ? { comparison: requestComparison(sessionId, request), revision: 1 }
            : undefined,
      );
    },
    openNote: (note, branchBase, request) => {
      const anchor = note.comparison;
      const { scope, requestNumber } = anchor;
      if ("headCommitId" in anchor) {
        const range = { baseCommitId: anchor.base, headCommitId: anchor.headCommitId };
        if (scope === "changeRequest" && requestNumber !== undefined && anchor.requestUrl) {
          setSelectedRequest(request);
          select(
            {
              ...requestComparison(sessionId, { number: requestNumber, url: anchor.requestUrl }),
              range: { ...range, requestUrl: anchor.requestUrl },
            },
            note,
          );
        } else if (scope === "branch") {
          select({ scope, sessionId, ...(branchBase && { base: branchBase }), range }, note);
        }
      } else if (scope === "changes") {
        select({ scope, sessionId }, note);
      }
    },
  };
}

type Supplied = ServedDaemonCall<ReviewComparison>;

interface Selection {
  readonly comparison: CheckoutComparison;
  readonly restore?: boolean;
  readonly picked?: ReviewCommit;
  readonly file?: ReviewFileVisit;
  readonly supplied?: symbol;
  readonly target?: ReviewLine;
  readonly revision: number;
}

interface Reading {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly stale?: boolean;
  readonly picked?: ReviewCommit | undefined;
  readonly lost?: AbortSignal | undefined;
  readonly request?: CheckoutComparison | undefined;
  readonly comparison?: CheckoutComparison | undefined;
  readonly revision?: number | undefined;
  readonly change?: ReviewChange | undefined;
  readonly refreshFailed?: ExtendedRefusal | undefined;
}

function selectedCommit(comparison: CheckoutComparison): string | undefined {
  if (comparison.scope === "changes") return;
  return comparison.commitId ?? (comparison.range && comparisonRequestKey(comparison));
}
