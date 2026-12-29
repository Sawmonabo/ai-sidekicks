import { ChatArtifacts } from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useMemo } from "react";

import type { RouteNavigation } from "#renderer/components/RouteLink/RouteLink.js";
import { WebLinkProvider } from "#renderer/components/Markdown/WebLink.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import { useOpenWebLink } from "#renderer/services/daemon/session/hooks/useOpenWebLink.js";
import { transcriptBodyReadThroughDaemon } from "#renderer/services/daemon/transcript/body.js";
import { transcriptPageReadThroughDaemon } from "#renderer/services/daemon/transcript/page.js";
import { sessionMessageAnchorCursor } from "#renderer/routing/readers.js";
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
  const navigation = useLinkNavigation(context);
  const machine = useMachineName(bridge.remote ? bridge : undefined);
  const openLink = useOpenWebLink(bridge, context.frameStore, context.sessionStore);
  const readTranscriptPage = useMemo(() => transcriptPageReadThroughDaemon(bridge), [bridge]);
  const readTranscriptBody = useMemo(() => transcriptBodyReadThroughDaemon(bridge), [bridge]);

  return (
    <PaneFrame
      kind="transcript"
      {...(props.onClose === undefined ? {} : { onClose: props.onClose })}
    >
      <WebLinkProvider
        open={openLink}
        navigation={navigation}
        machine={bridge.remote ? machine : undefined}
      >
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
      </WebLinkProvider>
    </PaneFrame>
  );
}

/** The same feed at pane scale. Only the child expansion can page this log. */
export function ChildTranscript(props: ChildConversationProps): React.JSX.Element {
  const { frameStore, bridge } = props.context;
  const navigation = useLinkNavigation(props.context);
  const machine = useMachineName(bridge.remote ? bridge : undefined);
  const openLink = useOpenWebLink(bridge, frameStore, props.sessionStore);
  const { connection } = useMainProcessState(frameStore);
  const readTranscriptBody = useMemo(() => transcriptBodyReadThroughDaemon(bridge), [bridge]);
  return (
    <WebLinkProvider
      open={openLink}
      navigation={navigation}
      machine={bridge.remote ? machine : undefined}
    >
      <ConversationFiles session={props.context.sessionStore} frameStore={frameStore}>
        <ChatArtifacts value={undefined}>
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
              hasLaterChildPage={props.hasLaterChildPage}
              readTranscriptBody={readTranscriptBody}
              isServiceUnreachable={
                connection.kind !== "unreported" && serviceBootStageOf(connection) !== "answered"
              }
            />
          </WorkflowWindow>
        </ChatArtifacts>
      </ConversationFiles>
    </WebLinkProvider>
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

function useLinkNavigation({
  bridge,
  frameStore,
}: Pick<TranscriptPaneContext, "bridge" | "frameStore">): RouteNavigation {
  const { machines } = bridge;
  return useMemo<RouteNavigation>(
    () =>
      machines
        ? {
            navigate(target) {
              if (target.kind === "session")
                machines.openAddress(target, () => frameStore.navigate(target));
              else frameStore.navigate(target);
            },
          }
        : frameStore,
    [machines, frameStore],
  );
}
