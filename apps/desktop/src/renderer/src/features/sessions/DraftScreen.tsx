import { createElement, useEffect } from "react";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import {
  findComposerRenderers,
  type DraftComposerProps,
} from "#renderer/registries/composer/registry.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { CloneLine } from "./clone/components/CloneLine.js";
import { sessionDraftAt, type SessionDraft } from "./destination-acts.js";
import { useSessionStartFlight } from "./hooks/useSessionStartFlight.js";
import { useDraftLead } from "./lead/hooks/useDraftLead.js";
import { pendingCreate } from "./new-session/create.js";
import { SessionFrame } from "./SessionFrame.js";
import { SessionsScreen } from "./SessionsScreen.js";
import { startSession } from "./start.js";

/** A draft is local to its originating window. A stale address opens the empty sessions view. */
export function DraftScreen(context: ScreenContext): React.JSX.Element {
  const { route } = context;
  const draft = route.kind === "draft" ? sessionDraftAt(context, route.draftId) : undefined;
  return draft === undefined ? (
    <SessionsScreen frameStore={context.frameStore} />
  ) : (
    <DraftConversation context={context} draft={draft} />
  );
}

function DraftConversation({
  context,
  draft,
}: {
  readonly context: ScreenContext;
  readonly draft: SessionDraft;
}): React.JSX.Element {
  const { bridge, draftStore, frameStore, route } = context;
  const { draftId, held, project } = draft;
  const clock = useClock();
  const { recheckDirectory } = useAttention();
  const flight = useSessionStartFlight(held);
  const choice = useDraftLead({
    bridge,
    frameStore,
    project,
    held,
    disabled: flight.isOutstanding,
  });
  // Only a person's pick overrides the driver's fresh reading at session creation.
  const controls = choice.explicitControls;
  const request = pendingCreate({
    project,
    defaultCheckout: choice.defaultCheckout,
    lead: choice.lead,
    permissionLevel: controls.permissionLevel,
    sessionMode: controls.sessionMode,
  });
  const start: DraftComposerProps["start"] =
    flight.isOutstanding || request === undefined
      ? undefined
      : (promote) => startSession({ context, draft, flight, request, recheckDirectory, promote });

  const renderers = findComposerRenderers();
  if (renderers === undefined) {
    throw new Error("No composer is registered for new sessions.");
  }
  const startClone =
    draft.isClone && start !== undefined
      ? () => {
          void start((store) => {
            renderers.promote({ draftStore, draftId }, bridge, store, clock);
          });
        }
      : undefined;
  // Clone is an explicit submit. Start once its lead is ready, then wait for a person's retry.
  useEffect(() => {
    if (!flight.hasStarted) {
      startClone?.();
    }
  });

  const { refusal } = flight;
  return (
    <SessionFrame
      context={context}
      sessionId={undefined}
      draftShape={project === undefined ? "chat" : "project"}
      workingLine={
        <>
          {choice.notice}
          {draft.isClone ? <CloneLine bridge={bridge} projectId={draft.project.projectId} /> : null}
          {draft.isClone && refusal !== undefined ? (
            <InlineRefusal
              code={refusal.code}
              detail={`Couldn't start session · ${refusalCause(refusal.code, refusal.reason, refusal.detail)}`}
              attempt={refusal}
              onTryAgain={startClone}
              isQuiet
            />
          ) : null}
        </>
      }
      transcript={
        <ErrorBoundary regionName="conversation" clock={clock}>
          {createElement(renderers.draftMessages, { draftStore, draftId })}
        </ErrorBoundary>
      }
      composer={createElement(renderers.draft, {
        bridge,
        frameStore,
        draftStore,
        route,
        draftId,
        projectName: project?.name,
        controls: choice.chips,
        boundPercent: choice.boundPercent,
        start: draft.isClone ? undefined : start,
      })}
    />
  );
}
