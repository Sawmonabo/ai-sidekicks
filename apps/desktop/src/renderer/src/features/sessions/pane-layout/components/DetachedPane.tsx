import { ConversationLockContext } from "#renderer/hooks/useConversationLock.js";
import { useEffect, useLayoutEffect, useRef } from "react";
import { PaneEdgeDragContext } from "#renderer/components/PaneEdge/drag-context.js";
import { usePaneEdgeDrag } from "#renderer/components/PaneEdge/hooks/usePaneEdgeDrag.js";
import { PaneControlsContext } from "#renderer/components/PaneFrame/controls.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { ViewDismissalsContext } from "#renderer/hooks/useViewDismissal.js";
import { useSessionDismissals } from "#renderer/registries/keybindings/hooks/useSessionDismissals.js";
import { closesPane } from "../acts.js";
import type { BlockPaneAddress } from "#renderer/routing/panes/address.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { ApprovalSession } from "#renderer/store/session/approval.js";
import { canEditSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { WINDOW_HEIGHT_FLOOR_REM } from "#renderer/styles/palette.js";
import { useKeptPaneSizes } from "../hooks/useKeptPaneSizes.js";
import { paneWindowSizePx } from "../widths.js";
import { ArtifactReader } from "../../components/ArtifactReader/ArtifactReader.js";
import { SessionListingNotice } from "../../components/SessionListingNotice.js";
import { TransferLine } from "../../transfer/TransferLine.js";
import { UndoReceipt } from "../../components/UndoReceipt.js";
import { RunningCommands } from "../../components/RunningCommands.js";
import { PaneBody } from "./PaneBody.js";

/** A pane in its own window keeps the session binding even after its view closes. */
export function DetachedPane({
  context,
  address,
  windowId,
  onReturn,
}: {
  readonly context: ScreenContext;
  readonly address: BlockPaneAddress;
  readonly windowId: string;
  readonly onReturn: () => void;
}): React.JSX.Element {
  const { bridge, frameStore, sessionStore, uiStateStore, draftStore, paneRegistry } = context;
  const clock = useClock();
  useLayoutEffect(() => {
    // A restored pane may be the only remaining access to this session. Preparation shares
    // the conversation's owner and opens no draft stream until an edit actually needs it.
    if (sessionStore)
      findComposerRenderers()?.prepareDraft(bridge, sessionStore, draftStore, clock);
  }, [bridge, sessionStore, draftStore, clock]);
  const { directory } = useAttention();
  const entry = sessionStore && listedSessionOf(directory, sessionStore.sessionId, "lastListed");
  const { isCommandTarget, isOnScreen } = useSessionViews();
  const DetachedInterrupt = findComposerRenderers()?.detachedInterrupt;
  const editable = !!entry && canEditSession(entry);
  const showCommands = address.kind === "agents" && editable;

  const isPassive = useWindowStore(frameStore, (state) => state.detachedAction !== "raise");
  const restoredReview = useWindowStore(frameStore, (state) => state.detachedReview);
  const returning = useWindowStore(frameStore, (state) => state.isReturningPane);
  const sizes = useKeptPaneSizes(uiStateStore);
  const pane = useRef<HTMLDivElement>(null);
  const dismissals = useSessionDismissals(pane);
  const edgeDrag = usePaneEdgeDrag();
  const root = useRootFontSizePx();
  const descriptor = paneRegistry.descriptorFor(address.kind);
  useEffect(() => {
    void bridge.window
      .setMinimumSize?.(windowId, {
        width: paneWindowSizePx(address.kind, root).minimumWidth,
        height: WINDOW_HEIGHT_FLOOR_REM * root,
      })
      .catch((error: unknown) => {
        recordRejectedRequest("sessions/DetachedPane", "minimum-size-not-set", error);
      });
  }, [address.kind, bridge, windowId, root]);
  if (!descriptor) throw new Error(`No registered ${address.kind} pane.`);
  return (
    <div
      data-pane-id={windowId}
      ref={pane}
      onKeyDownCapture={dismissals.onKeyDownCapture}
      onKeyDown={(event) => {
        if (!returning && closesPane(event, address.kind)) {
          event.preventDefault();
          onReturn();
        }
      }}
      style={{ display: "flex", flexDirection: "column", height: "100%" }}
    >
      {!entry || entry.frozen ? (
        <>
          {entry ? <TransferLine key={entry.sessionId} row={entry} /> : <SessionListingNotice />}
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={onReturn}
            disabled={returning}
          >
            Return to session
          </button>
        </>
      ) : (
        <PaneEdgeDragContext value={edgeDrag}>
          <PaneControlsContext
            value={{
              onClose: onReturn,
              window: {
                label: returning ? "Returning to session…" : "Return to session",
                toggle: onReturn,
              },
              ...(address.kind === "diff"
                ? {
                    fileColumn: {
                      widthPx: sizes.fileColumnWidthPx,
                      setWidth: sizes.setFileColumnWidth,
                    },
                  }
                : {}),
            }}
          >
            <ViewDismissalsContext value={dismissals.view}>
              <ConversationLockContext
                value={editable ? entry.conversation : { writer: "readOnly" }}
              >
                {address.kind === "inspector" &&
                  sessionStore &&
                  !isOnScreen(sessionStore.sessionId) && <UndoReceipt session={sessionStore} />}
                <RunningCommands
                  bridge={bridge}
                  sessionStore={showCommands ? sessionStore : undefined}
                >
                  <ApprovalSession value={showCommands ? sessionStore : undefined}>
                    <PaneBody
                      descriptor={descriptor}
                      context={{
                        ...address,
                        paneId: windowId,
                        isPassive,
                        restoredReview,
                        bridge,
                        frameStore,
                        sessionStore,
                        uiStateStore,
                        draftStore,
                      }}
                      isSessionOpen={sessionStore !== undefined}
                    />
                  </ApprovalSession>
                </RunningCommands>
                {DetachedInterrupt &&
                  sessionStore &&
                  isCommandTarget &&
                  !isOnScreen(sessionStore.sessionId) &&
                  editable &&
                  (entry?.workflowDefinitionId ?? sessionStore.snapshot().workflowDefinitionId) ===
                    undefined && (
                    <DetachedInterrupt
                      key={sessionStore.sessionId}
                      bridge={bridge}
                      sessionStore={sessionStore}
                    />
                  )}
              </ConversationLockContext>
              {address.kind === "diff" && sessionStore && (
                <ArtifactReader
                  key={sessionStore.sessionId}
                  session={sessionStore}
                  frameStore={frameStore}
                  bridge={bridge}
                />
              )}
            </ViewDismissalsContext>
          </PaneControlsContext>
        </PaneEdgeDragContext>
      )}
    </div>
  );
}
