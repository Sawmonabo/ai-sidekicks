// The diff pane body, Review: over a workflow run, what the run changed between two of its
// snapshot points; over a checkout, the change set it was handed or the empty state for that
// checkout.

import "./DiffPane.css";

import { StoredFile } from "./StoredFile/StoredFile.js";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { PaneFrame, TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { paneEntityKey } from "#renderer/routing/panes/entity-record.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import { CheckoutReview } from "./CheckoutReview.js";
import { CloudAttemptReview } from "./CloudAttemptReview.js";
import { DiffChangeSet } from "./DiffChangeSet.js";
import { RUN_DIFF_LOADING_TITLE, WorkflowRunReview } from "./WorkflowRunReview.js";
import { type DiffModel } from "../model.js";
import { comparisonKey, type ReviewView } from "../history.js";
import { useReviewHistory } from "../hooks/useReviewHistory.js";

/**
 * This body's address arm, narrowed by the pane registry's `PaneContextOf`, so `entity` is
 * required and limited to the kinds a diff opens over.
 */
type DiffPaneContext = PaneContextOf<"diff">;

/**
 * The checkout kinds a diff can view, read off the address rather than listed: a kind added in
 * `routing/panes/address.ts` fails to compile in the table below until its copy exists. A
 * workflow run is drawn by its own body and never reaches this copy.
 */
type DiffCheckoutKind = Exclude<
  DiffPaneContext["entity"]["kind"],
  "workflow-run" | "cloud-task" | "artifact"
>;

/** What the pane says when no diff has been asked for, per subject kind; never blank. */
const EMPTY_STATE_COPY: Readonly<
  Record<DiffCheckoutKind, { readonly title: string; readonly detail: string }>
> = {
  workspace: {
    title: "No diff has been asked for",
    detail:
      "None has been requested for this workspace, so the app is not " +
      "reporting that nothing changed.",
  },
  worktree: {
    title: "No diff has been asked for",
    detail:
      "None has been requested for this execution root, so the app is " +
      "not reporting that nothing changed.",
  },
};

/** What the diff pane is drawn from. */
export interface DiffPaneProps {
  readonly context: DiffPaneContext;
  /** A change set to render, for a caller that already holds a model. */
  readonly diff?: DiffModel;
}

/**
 * The diff pane body: a workflow run's comparison, read by the pane; otherwise the change set
 * when one is held, or the empty state.
 */
export function DiffPane(props: DiffPaneProps): React.JSX.Element {
  const { context, diff } = props;
  const { entity } = context;
  const sessionId = context.sessionStore?.sessionId;
  const clock = useClock();
  const history = useReviewHistory(
    entity.kind === "artifact" ? undefined : context.sessionStore,
    context.uiStateStore,
  );
  const view: ReviewView = {
    store: context.uiStateStore,
    history,
    bridge: context.bridge,
    restoredReview: context.restoredReview,
    openPicture: (name, read) => {
      if (!sessionId) return;
      context.frameStore.paneOpenRequests.openArtifact({
        sessionId,
        name,
        read,
        visit: crypto.randomUUID(),
      });
    },
  };

  return (
    <PaneFrame
      kind="diff"
      heading={entity.kind === "artifact" ? TITLE_BY_PANE_KIND.file : undefined}
    >
      {entity.kind === "artifact" ? (
        <StoredFile
          key={paneEntityKey(entity)}
          session={context.sessionStore}
          line={entity.line}
          artifactId={entity.id as ArtifactId}
          name={entity.name}
          bridge={context.bridge}
        />
      ) : context.sessionStore && !history ? (
        <div className="meridian-diff-pane__empty-state">
          <LoadingNotice clock={clock} placement="block" title={RUN_DIFF_LOADING_TITLE} />
        </div>
      ) : entity.kind === "cloud-task" || entity.kind === "workflow-run" ? (
        context.sessionStore === undefined ? (
          // The session's store is still opening; the read names the session it asks about.
          <div className="meridian-diff-pane__empty-state">
            <LoadingNotice clock={clock} placement="block" title={RUN_DIFF_LOADING_TITLE} />
          </div>
        ) : entity.kind === "cloud-task" ? (
          <CloudAttemptReview session={context.sessionStore} view={view} task={entity} />
        ) : (
          <WorkflowRunReview
            view={view}
            request={{
              sessionId: sessionId as SessionId,
              scope: "workflowRun",
              workflowRunId: entity.id as WorkflowRunId,
              from: entity.from,
              to: entity.to,
            }}
          />
        )
      ) : diff !== undefined ? (
        <DiffChangeSet diff={diff} view={view} key={comparisonKey(diff, undefined)} />
      ) : context.sessionStore !== undefined ? (
        <CheckoutReview
          key={sessionId}
          view={view}
          session={context.sessionStore}
          requests={context.frameStore.paneOpenRequests}
        />
      ) : (
        <div className="meridian-diff-pane__empty-state">
          <Nothing
            kind="not-checked"
            placement="block"
            title={EMPTY_STATE_COPY[entity.kind].title}
            detail={EMPTY_STATE_COPY[entity.kind].detail}
          />
        </div>
      )}
    </PaneFrame>
  );
}
