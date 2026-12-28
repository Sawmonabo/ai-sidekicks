import { createElement } from "react";
import { useStore } from "zustand";

import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import {
  findComposerRenderers,
  type DraftComposerProps,
} from "#renderer/registries/composer/registry.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { CloneLine } from "./clone/components/CloneLine.js";
import { sessionDraftAt, type CloneDraft, type SessionDraft } from "./destination-acts.js";
import { useDraftStart } from "./hooks/useDraftStart.js";
import { SessionFrame } from "./SessionFrame.js";
import { SessionsScreen } from "./SessionsScreen.js";

/** A draft belongs to the window that accepted it. A stale address opens the empty sessions view. */
export function DraftScreen(context: ScreenContext): React.JSX.Element {
  const { route } = context;
  const draft = route.kind === "draft" ? sessionDraftAt(context, route.draftId) : undefined;
  if (draft === undefined) {
    return <SessionsScreen frameStore={context.frameStore} bridge={context.bridge} />;
  }
  return draft.isClone ? (
    <CloneConversation context={context} draft={draft} />
  ) : (
    <UnsentConversation context={context} draft={draft} />
  );
}

interface ConversationProps {
  readonly context: ScreenContext;
  readonly draft: SessionDraft;
}

function UnsentConversation({ context, draft }: ConversationProps): React.JSX.Element {
  const { choice, flight, start } = useDraftStart(context, draft);
  return (
    <DraftConversation
      context={context}
      draft={draft}
      providerName={choice.lead?.providerName}
      controls={choice.chips}
      chooseModel={choice.chooseModel}
      compaction={choice.compaction}
      start={start}
      isStartingSession={flight.isOutstanding}
      workingLine={choice.notice}
    />
  );
}

function CloneConversation({
  context,
  draft,
}: {
  readonly context: ScreenContext;
  readonly draft: CloneDraft;
}): React.JSX.Element {
  const view = useStore(draft.view.readable);
  const refusal = view?.refusal;
  return (
    <DraftConversation
      context={context}
      draft={draft}
      providerName={view?.providerName}
      controls={view?.chips}
      compaction={view?.compaction}
      start={undefined}
      isStartingSession={view?.isOutstanding === true}
      workingLine={
        <>
          {view?.notice}
          <CloneLine
            bridge={context.bridge}
            frameStore={context.frameStore}
            projectId={draft.project.projectId}
          />
          {refusal === undefined ? null : (
            <InlineRefusal
              code={refusal.code}
              detail={refusedActWords("start session", refusal)}
              attempt={refusal}
              onTryAgain={view?.retry}
              isQuiet
            />
          )}
        </>
      }
    />
  );
}

function DraftConversation({
  context,
  draft,
  workingLine,
  ...composer
}: ConversationProps &
  Pick<
    DraftComposerProps,
    "providerName" | "controls" | "compaction" | "start" | "isStartingSession" | "chooseModel"
  > & {
    readonly workingLine: React.ReactNode;
  }): React.JSX.Element {
  const { bridge, draftStore, frameStore, route } = context;
  const { draftId, project } = draft;
  const clock = useClock();
  const renderers = findComposerRenderers();
  if (renderers === undefined) {
    throw new Error("No composer is registered for new sessions.");
  }
  return (
    <SessionFrame
      sessionId={undefined}
      draftShape={project === undefined ? "chat" : "project"}
      workingLine={workingLine}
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
        projectId: project?.projectId,
        ...composer,
      })}
    />
  );
}
