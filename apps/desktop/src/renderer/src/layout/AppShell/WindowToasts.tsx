import { useEffect } from "react";
import { useStore } from "zustand";
import { Toast } from "#renderer/components/Toast/Toast.js";
import { ToastStack } from "#renderer/components/Toast/ToastStack.js";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { routeSessionId, sessionRoute } from "#renderer/routing/readers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { sessionDisplayTitleOf } from "#renderer/store/session/directory/display-title.js";
import { canOpenSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { isScreenBehindList, type WindowStore } from "#renderer/store/window/store.js";

/** Both a detached pane and the full frame present notices through their own window announcer. */
export function WindowToasts({
  frameStore,
  isActiveWindow,
  isCovered,
}: {
  readonly frameStore: WindowStore;
  readonly isActiveWindow: boolean;
  readonly isCovered: boolean;
}): React.JSX.Element | null {
  const clock = useClock();
  const { machines } = usePlatformBridge();
  const { directory } = useAttention();
  const { toasts } = frameStore;
  const stack = useStore(toasts.readable);
  const route = useWindowStore(frameStore, (state) => state.route);
  const behindList = useWindowStore(frameStore, isScreenBehindList);
  const modal = useWindowStore(frameStore, (state) => state.isModalDialogOpen);
  const focused = useWindowStore(frameStore, (state) => state.isWindowFocused);
  const active = isActiveWindow && focused && !isCovered && !modal;
  // Keep a local note mounted in the background so its remaining time survives focus changes.
  const visible = stack.filter((item) => ("owner" in item ? item.owner === frameStore : active));
  useEffect(() => {
    if (active) for (const item of visible) toasts.markAnnounced(item);
  }, [active, visible, toasts]);
  if (visible.length === 0) return null;
  return (
    <ToastStack isCovered={isCovered || modal}>
      {visible.reverse().map((toast) => {
        const target = "source" in toast ? toast.target : undefined;
        const elsewhere = target !== undefined && target.machineId !== machines?.current;
        const sessionId = "owner" in toast ? toast.sessionId : target?.sessionId;
        const otherSession =
          sessionId !== undefined &&
          (elsewhere || behindList || routeSessionId(route) !== sessionId);
        const row = otherSession && !elsewhere ? listedSessionOf(directory, sessionId) : undefined;
        const session =
          target && otherSession && machines && !row
            ? {
                name: target.name,
                onOpen: () => {
                  if (!toasts.readable.getState().includes(toast)) return;
                  const destination = sessionRoute(target.sessionId, undefined);
                  if (elsewhere) machines.openOn(target.machineId, destination);
                  else
                    frameStore.navigate(destination, { afterCommit: () => toasts.dismiss(toast) });
                },
              }
            : row && {
                name: formatWireString(sessionDisplayTitleOf(row).text),
                onOpen: canOpenSession(row)
                  ? (committed: () => void) => {
                      if (!toasts.readable.getState().includes(toast)) return;
                      frameStore.navigate(sessionRoute(row.sessionId, undefined), {
                        afterCommit: (destination) => {
                          committed();
                          toasts.dismiss(toast);
                          queueMicrotask(() => {
                            if (destination.activeSessionId === row.sessionId)
                              destination.focusSelectedView();
                          });
                        },
                      });
                    }
                  : undefined,
              };
        return (
          <Toast
            key={toast.id}
            title={toast.title}
            detail={toast.detail}
            ink={toast.ink}
            leaving={toast.leaving}
            act={toast.act}
            session={session}
            isWindowFocused={active}
            isStanding={toasts.wasAnnounced(toast)}
            attempt={"source" in toast ? toast.revision : toast.id}
            isShownInline={!behindList && "source" in toast && toast.shownOnPage?.(route) === true}
            clock={clock}
            onGone={() => toasts.dismiss(toast)}
          />
        );
      })}
    </ToastStack>
  );
}
