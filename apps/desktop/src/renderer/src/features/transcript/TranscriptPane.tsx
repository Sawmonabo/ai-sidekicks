// The transcript pane: the address it hands the shared pane chrome, the registered row renderer
// its rows are drawn with, the `transcript.read` its history is read through and the
// `transcript.body.read` an opened large body is read with. The close control is not defaulted: a
// control nobody can perform is left out, so a close prop is forwarded only where the caller owns
// the pane.

import { ChatArtifacts } from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useMemo } from "react";

import { OpenWebLink } from "#renderer/components/Markdown/WebLink.js";
import { useOpenWebLink } from "#renderer/services/daemon/session/hooks/useOpenWebLink.js";
import { transcriptBodyReadThroughDaemon } from "#renderer/services/daemon/transcript/body.js";
import { transcriptPageReadThroughDaemon } from "#renderer/services/daemon/transcript/page.js";
import { routeSessionId, sessionMessageAnchorCursor } from "#renderer/routing/readers.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { serviceBootStageOf } from "#renderer/store/window/main-process-state.js";
import { goneSessionRaiseOfThisMove } from "#renderer/store/window/store.js";
import { PaneFrame } from "#renderer/components/PaneFrame/PaneFrame.js";
import { findTranscriptRowRenderer, type TranscriptRowRenderer } from "./rows/renderer.js";
import { type PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { ChildConversationProps } from "#renderer/registries/transcript/child.js";
import { TranscriptFeed } from "./feed/components/TranscriptFeed.js";
import { ConversationFiles } from "./rows/ConversationFiles.js";
import { WorkflowWindow } from "./rows/WorkflowRow.js";
import { CloudTasksProvider } from "./cloud/CloudTasksProvider.js";
import { TranscriptPaneBody } from "./feed/components/TranscriptPaneBody.js";

/** The pane context narrowed to the transcript arm, using the pane registry's own narrowing. */
export type TranscriptPaneContext = PaneContextOf<"transcript">;

/** What a pane layout hands the transcript pane: its context and the close control it may offer. */
export interface TranscriptPaneProps {
  readonly context: TranscriptPaneContext;
  /** Supplied by whatever owns this pane's lifetime. Absent, no close is offered. */
  readonly onClose?: () => void;
}

/** The transcript pane: the chrome around the feed of the session the route names. */
export function TranscriptPane(props: TranscriptPaneProps): React.JSX.Element {
  const { context } = props;

  // Read through the store's selector so the pane follows a new address within its session; the
  // router mounts the screen anew for another session.
  const view = useSessionViews();
  const route = useWindowStore(context.frameStore, (state) => view.route ?? state.route);
  const routeWriteCount = useWindowStore(
    context.frameStore,
    (state) => view.routeWriteCount ?? state.routeWriteCount,
  );
  // The feed keeps the line until the next act itself, keyed on the arrival it draws for.
  const goneSessionTarget = useWindowStore(
    context.frameStore,
    (state) => goneSessionRaiseOfThisMove(state)?.target,
  );
  // A waiting row reads `Queued` while the service, once reported, does not answer.
  const { connection } = useMainProcessState(context.frameStore);
  const isServiceUnreachable =
    connection.kind !== "unreported" && serviceBootStageOf(connection) !== "answered";
  const { bridge } = context;
  const openLink = useOpenWebLink(bridge, context.frameStore, context.sessionStore);
  const readTranscriptPage = useMemo(() => transcriptPageReadThroughDaemon(bridge), [bridge]);
  const readTranscriptBody = useMemo(() => transcriptBodyReadThroughDaemon(bridge), [bridge]);

  return (
    <PaneFrame
      kind="transcript"
      sessionId={routeSessionId(route)}
      // Straight through, including the absent arm: an unattributed pane sets no hue and the
      // sheet's neutral fallback applies.
      {...(props.onClose === undefined ? {} : { onClose: props.onClose })}
    >
      <OpenWebLink value={openLink}>
        <ConversationFiles session={context.sessionStore} frameStore={context.frameStore}>
          <WorkflowWindow value={context.frameStore}>
            <CloudTasksProvider session={context.sessionStore} frameStore={context.frameStore}>
              <TranscriptPaneBody
                uiStateStore={context.uiStateStore}
                rowRenderer={registeredTranscriptRowRenderer()}
                sessionStore={context.sessionStore}
                messageAnchorCursor={sessionMessageAnchorCursor(route)}
                routeWriteCount={routeWriteCount}
                goneSessionTarget={view.isFocused ? goneSessionTarget : undefined}
                readTranscriptPage={readTranscriptPage}
                readTranscriptBody={readTranscriptBody}
                isServiceUnreachable={isServiceUnreachable}
              />
            </CloudTasksProvider>
          </WorkflowWindow>
        </ConversationFiles>
      </OpenWebLink>
    </PaneFrame>
  );
}

/** The same feed at pane scale. Only the child expansion can page this log. */
export function ChildTranscript(props: ChildConversationProps): React.JSX.Element {
  const { frameStore, bridge } = props.context;
  const openLink = useOpenWebLink(bridge, frameStore, props.sessionStore);
  const { connection } = useMainProcessState(frameStore);
  const readTranscriptBody = useMemo(() => transcriptBodyReadThroughDaemon(bridge), [bridge]);
  return (
    <OpenWebLink value={openLink}>
      <ChatArtifacts value={undefined}>
        <ConversationFiles session={props.sessionStore} frameStore={frameStore}>
          <WorkflowWindow value={frameStore}>
            <TranscriptFeed
              child={props.child}
              parentStore={props.context.sessionStore}
              isActive={props.isFocused}
              rowRenderer={registeredTranscriptRowRenderer()}
              feedLabel={props.child.head.agentName ?? "Sidekick"}
              sessionStore={props.sessionStore}
              messageAnchorCursor={props.messageAnchorCursor}
              readChildPage={props.readChildPage}
              readTranscriptBody={readTranscriptBody}
              isServiceUnreachable={
                connection.kind !== "unreported" && serviceBootStageOf(connection) !== "answered"
              }
            />
          </WorkflowWindow>
        </ConversationFiles>
      </ChatArtifacts>
    </OpenWebLink>
  );
}

/**
 * The registered row renderer, which the pane's lazily loaded body registers before the
 * pane can render. Its absence is a composition defect rather than a state to draw.
 */
function registeredTranscriptRowRenderer(): TranscriptRowRenderer {
  const renderer = findTranscriptRowRenderer();
  if (renderer === undefined) {
    throw new Error(
      "No transcript row renderer is registered. The transcript pane's " +
        "body registers it when it loads.",
    );
  }
  return renderer;
}
