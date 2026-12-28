// The open session owns its saved panes. Their read and save failures go to diagnostics while
// the pane layout keeps the arrangement on screen, including unsaved changes.

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { payloadOf } from "#renderer/store/session/entities/vocabulary.js";
import { ConversationLockContext } from "#renderer/hooks/useConversationLock.js";
import { createElement, useCallback, useMemo, useSyncExternalStore } from "react";

import {
  diagnosticStampAt,
  windowDiagnosticCapture,
} from "#renderer/lib/diagnostic-capture/capture.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { useReviewMenu } from "./header/hooks/useReviewMenu.js";
import { useSessionHeaderRead } from "./header/hooks/useSessionHeaderRead.js";
import type { SessionPaneControls } from "./header/panes.js";
import { usePreview } from "#renderer/services/daemon/session/hooks/usePreview.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type Clock } from "#renderer/lib/clock.js";
import { routeSessionId } from "#renderer/routing/readers.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { canEditSession } from "#renderer/store/session/directory/state.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { isUnreadableRecordRefusal } from "#renderer/store/persistence/durable-view-state.js";

import { ChatArtifactList } from "./components/ChatArtifactList.js";
import { ArtifactReader } from "./components/ArtifactReader/ArtifactReader.js";
import { CloneLine } from "./clone/components/CloneLine.js";
import { cloningSessionFor } from "./start.js";
import { RunningCommands } from "./components/RunningCommands.js";
import { SessionCatchUpLine } from "./components/SessionCatchUpLine.js";
import { PaneBody } from "./pane-layout/components/PaneBody.js";
import { usePaneLayoutStore } from "./pane-layout/hooks/usePaneLayoutStore.js";
import type { SessionPane } from "./pane-layout/state.js";
import { usePaneLayoutPersistence } from "./pane-layout/hooks/usePaneLayoutPersistence.js";
import { usePaneOpenRequests } from "./pane-layout/hooks/usePaneOpenRequests.js";
import {
  findComposerRenderers,
  type ComposerProps,
  type ComposerRenderer,
} from "#renderer/registries/composer/registry.js";
import { parsePaneAddress } from "#renderer/routing/panes/parse-address.js";
import { type PaneContext } from "#renderer/registries/panes/context.js";
import { ChildNavigationContext } from "#renderer/registries/transcript/child.js";
import { workflowSession } from "#renderer/registries/workflows.js";
import { SessionListingNotice } from "./components/SessionListingNotice.js";
import { TransferLine } from "./transfer/TransferLine.js";
import { SessionFrame } from "./SessionFrame.js";
import { UndoReceipt } from "./components/UndoReceipt.js";

/** The stores and pane registry that belong to this session's window. */
export type SessionScreenProps = Pick<
  ScreenContext,
  | "bridge"
  | "frameStore"
  | "sessionStore"
  | "sessionStoreRegistry"
  | "uiStateStore"
  | "draftStore"
  | "route"
  | "paneRegistry"
>;

/** The open session's panes, transcript and composer, each mounted through its own registry. */
export function SessionScreen(props: SessionScreenProps): React.JSX.Element {
  const sessionId = routeSessionId(props.route);
  const { title, entry, lastEntry, actions } = useSessionHeaderRead(sessionId, undefined);
  const isDirectoryCurrent = actions?.isDirectoryCurrent;
  const wireSessionId = sessionId === undefined ? undefined : readSessionId(sessionId);
  const clone =
    props.sessionStore === undefined
      ? undefined
      : cloningSessionFor(props, props.sessionStore, entry);
  const registry = props.paneRegistry;
  const layout = usePaneLayoutStore();
  const isModalDialogOpen = useWindowStore(props.frameStore, (state) => state.isModalDialogOpen);
  const clock = useClock();

  const saveRefused = useCallback(
    (refusal: Refusal, savedSessionId: string) => {
      recordRefusal(clock, "pane-layout-not-saved", `session ${savedSessionId}`, refusal);
    },
    [clock],
  );

  const paneSizesRefused = useCallback(
    (refusal: Refusal) => {
      recordRefusal(
        clock,
        isUnreadableRecordRefusal(refusal) ? "pane-sizes-not-read" : "pane-sizes-not-saved",
        "pane sizes",
        refusal,
      );
    },
    [clock],
  );

  const restoreRefused = useCallback(
    (refusal: Refusal, restoredSessionId: string) => {
      recordRefusal(clock, "pane-layout-not-restored", `session ${restoredSessionId}`, refusal);
    },
    [clock],
  );

  const { onRestored, inspector } = usePaneOpenRequests({
    layout,
    requests: props.frameStore.paneOpenRequests,
    sessionId,
  });

  usePaneLayoutPersistence({
    bridge: props.bridge,
    clock,
    layout,
    uiStateStore: props.uiStateStore,
    sessionId,
    onSaveRefused: saveRefused,
    onRestoreRefused: restoreRefused,
    onRestored,
  });

  const paneContextFor = useCallback(
    (pane: SessionPane): PaneContext | Refusal => {
      if (pane.openRefusal) return pane.openRefusal;
      // The kind and entity arrive as a loose pair (a restored snapshot or a typed route),
      // so `parsePaneAddress` turns them into an address or a refusal here.
      const address = parsePaneAddress(pane.kind, pane.entity);
      if ("code" in address) {
        return address;
      }
      return {
        ...address,
        paneId: pane.paneId,
        isPassive: pane.isPassive === true,
        restoredReview: pane.restoredReview,
        bridge: props.bridge,
        frameStore: props.frameStore,
        sessionStore: props.sessionStore,
        uiStateStore: props.uiStateStore,
        draftStore: props.draftStore,
      };
    },
    [props.bridge, props.frameStore, props.sessionStore, props.uiStateStore, props.draftStore],
  );

  const { sessionStoreRegistry } = props;
  const tryAgain = useCallback(
    (sessionIdToReread: string) => {
      const refusal = sessionStoreRegistry.requestRefresh(sessionIdToReread, "user-request");
      if (refusal !== undefined) {
        recordRefusal(clock, "session-reread-refused", sessionIdToReread, refusal);
      }
    },
    [sessionStoreRegistry, clock],
  );

  const { sessionStore } = props;
  // Subscription routing follows the known session, even between complete listings.
  const isChat = lastEntry?.shape === "chat";
  const isReadOnly = lastEntry ? !canEditSession(lastEntry) : sessionId !== undefined;
  // Keep the live transition until the directory also shows the project. Restored history
  // and a repair already start as a project and must not open another pane.
  const copies = useSubjectScopedState(sessionStore ?? props.frameStore, sessionId, () => false);
  const { publish: showCopies } = copies;
  const subscribe = useCallback(
    (notify: () => void) => {
      if (!sessionStore) return () => undefined;
      return sessionStore.readable.subscribe((state, previous) => {
        if (
          previous.shape === "chat" &&
          state.shape === "project" &&
          previous.degradedCause === undefined &&
          state.degradedCause === undefined &&
          state.cursor > previous.cursor &&
          state.lastAdmittedEvents.some(
            (event) => (payloadOf(event, "session.converted")?.copiedCount ?? 0) > 0,
          )
        )
          showCopies(true);
        notify();
      });
    },
    [sessionStore, showCopies],
  );
  const workflowDefinitionId = useSyncExternalStore(
    subscribe,
    () => sessionStore?.snapshot().workflowDefinitionId ?? lastEntry?.workflowDefinitionId,
  );
  const isWorkflow = workflowDefinitionId !== undefined;
  const isOrdinaryChat = isChat && !isWorkflow;
  const preview = usePreview(props.bridge, isOrdinaryChat || isReadOnly ? undefined : sessionStore);
  const previewReason = isOrdinaryChat
    ? "Chats have no page or dev server. Convert to a project to preview one."
    : preview.pages?.pages.length || preview.servers?.length
      ? undefined
      : "No page or dev server yet.";
  const terminalReason = isChat
    ? "Chats have no repository for a terminal. Convert to a project to open one."
    : undefined;
  const togglePane = useCallback(
    (kind: "browser" | "terminal", opener: HTMLButtonElement | undefined) => {
      if (
        !isDirectoryCurrent?.() ||
        (kind === "browser" ? previewReason : terminalReason) !== undefined
      )
        return;
      const docked = layout.snapshot().panes.find((pane) => pane.kind === kind);
      if (docked) {
        layout.close(docked.paneId);
        return;
      }
      const { sessionsTrackList } = props.frameStore.getState();
      if (sessionsTrackList !== undefined)
        props.frameStore.toggleSessionsTrackList(sessionsTrackList);
      layout.open(
        { kind },
        {
          restoreFocus: opener ? () => opener.focus({ preventScroll: true }) : undefined,
        },
      );
    },
    [layout, props.frameStore, isDirectoryCurrent, previewReason, terminalReason],
  );
  const review = useReviewMenu(
    props.bridge,
    props.frameStore,
    layout,
    isReadOnly ? undefined : sessionStore,
    entry,
    isDirectoryCurrent,
    copies,
  );
  const controls = useMemo<SessionPaneControls | undefined>(
    () =>
      entry === undefined
        ? undefined
        : {
            sessionId: entry.sessionId,
            review: isWorkflow ? undefined : review,
            preview: { reason: previewReason, run: (opener) => togglePane("browser", opener) },
            terminal: isWorkflow
              ? undefined
              : {
                  reason: terminalReason,
                  run: (opener) => togglePane("terminal", opener),
                },
          },
    [entry, review, isWorkflow, previewReason, terminalReason, togglePane],
  );
  const WorkflowSession = workflowSession.renderer();
  const composer = findComposerRenderers();

  // The conversation's transcript, mounted by kind like a pane but standing outside the block, so
  // it is never moved, closed or taken full width.
  const transcriptContext = useMemo<PaneContext>(
    () => ({
      kind: "transcript",
      paneId: CONVERSATION_PANE_ID,
      bridge: props.bridge,
      frameStore: props.frameStore,
      sessionStore: props.sessionStore,
      uiStateStore: props.uiStateStore,
      draftStore: props.draftStore,
    }),
    [props.bridge, props.frameStore, props.sessionStore, props.uiStateStore, props.draftStore],
  );
  const transcriptDescriptor = registry.descriptorFor("transcript");
  // A kind with no registered body is a composition defect, not something to draw around.
  if (transcriptDescriptor === undefined) {
    throw new Error("no body is registered for the transcript pane kind");
  }

  const frame = (
    <SessionFrame
      headerStatus={
        !isReadOnly && props.sessionStore && <UndoReceipt session={props.sessionStore} />
      }
      reader={
        props.sessionStore === undefined ? null : (
          <ArtifactReader
            key={sessionId}
            session={props.sessionStore}
            frameStore={props.frameStore}
            bridge={props.bridge}
          />
        )
      }
      sessionId={sessionId}
      panes={
        isReadOnly
          ? undefined
          : {
              controls,
              sessionTitle: title?.text,
              inspector,
              isModalDialogOpen,
              layout,
              registry,
              paneContextFor,
              isSessionOpen: props.sessionStore !== undefined,
              uiStateStore: props.uiStateStore,
              onPaneSizesRefused: paneSizesRefused,
            }
      }
      transcript={
        isWorkflow && wireSessionId !== undefined && WorkflowSession !== undefined ? (
          <WorkflowSession
            key={wireSessionId}
            frameStore={props.frameStore}
            activity={{ kind: "history", sessionId: wireSessionId }}
          />
        ) : (
          <ChildNavigationContext value={!isReadOnly}>
            <PaneBody
              descriptor={transcriptDescriptor}
              context={transcriptContext}
              isSessionOpen={props.sessionStore !== undefined}
            />
          </ChildNavigationContext>
        )
      }
      workingLine={
        <>
          {!lastEntry && isReadOnly && <SessionListingNotice />}
          {actions && lastEntry && <TransferLine key={lastEntry.sessionId} row={lastEntry} />}
          {isReadOnly || props.sessionStore === undefined ? null : (
            <>
              {clone === undefined ? null : (
                <CloneLine
                  bridge={props.bridge}
                  frameStore={props.frameStore}
                  projectId={clone.projectId}
                />
              )}
              <SessionCatchUpLine sessionStore={props.sessionStore} onTryAgain={tryAgain} />
            </>
          )}
        </>
      }
      resting={props.sessionStore === undefined}
      composer={
        isReadOnly || composer === undefined ? null : isWorkflow ? (
          props.sessionStore === undefined ? null : (
            createElement(composer.pending)
          )
        ) : props.sessionStore === undefined ? (
          createElement(composer.resting)
        ) : (
          <OpenComposer
            renderOpen={composer.open}
            {...(clone?.waitForProject === undefined
              ? {}
              : { waitForProject: clone.waitForProject })}
            sessionStore={props.sessionStore}
            bridge={props.bridge}
            frameStore={props.frameStore}
            draftStore={props.draftStore}
            route={props.route}
          />
        )
      }
    />
  );
  // Adding a provider when the store opens would replace the layout under the boot cover.
  // Keep the providers mounted for this session and start their reads when the store arrives.
  const screen = (
    <ChatArtifactList
      key={sessionId}
      session={isChat && !isReadOnly ? sessionStore : undefined}
      frameStore={props.frameStore}
    >
      {frame}
    </ChatArtifactList>
  );
  const content =
    isReadOnly || composer === undefined || wireSessionId === undefined ? (
      screen
    ) : (
      <RunningCommands key={wireSessionId} bridge={props.bridge} sessionStore={sessionStore}>
        {createElement(composer.approvals, {
          bridge: props.bridge,
          frameStore: props.frameStore,
          sessionStore,
          children: screen,
        })}
      </RunningCommands>
    );
  return (
    <ConversationLockContext value={isReadOnly ? { writer: "readOnly" } : lastEntry?.conversation}>
      {content}
    </ConversationLockContext>
  );
}

/** The transcript's identity as a pane, the one the conversation mounts. */
const CONVERSATION_PANE_ID = "conversation";

/** The open composer, drawn from its own render so a throw in the renderer lands in its boundary. */
function OpenComposer(
  props: ComposerProps & { readonly renderOpen: ComposerRenderer },
): React.ReactNode {
  const { renderOpen, ...composerProps } = props;
  return renderOpen(composerProps);
}

/**
 * One warning in the window's diagnostic capture for a refusal, naming what was refused and the
 * refusal's code.
 */
function recordRefusal(clock: Clock, kind: string, refusedSubject: string, refusal: Refusal): void {
  windowDiagnosticCapture.record({
    at: diagnosticStampAt(clock),
    severity: "warning",
    source: "features/sessions",
    kind,
    detail: `${refusedSubject}: ${refusal.code}`,
  });
}
