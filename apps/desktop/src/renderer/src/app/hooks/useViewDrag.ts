import { WINDOW_CAPTION_HEIGHT } from "#shared/window/size.js";
import { useCallback, useEffect, useRef } from "react";
import { isConsoleWindowId } from "#shared/window/frame-name.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { ReorderDropBeyond } from "#renderer/lib/reorder-drag.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { SessionView } from "#renderer/store/window/layout/views.js";
import type { WindowStores } from "../window/stores.js";

const VIEW_TYPE = "application/x-sidekicks-session-view";

/** Cross-window part of a title drag. Within one window the row owns capture and rearrangement. */
export function useViewDrag(
  windows: WindowStores,
  context: ScreenContext,
  owner: Window,
): ViewDrag {
  const { bridge, frameStore } = context;
  const track = bridge.window.trackViewDrag;
  const native = bridge.app.usesNativeViewDrag === true && track !== undefined;
  const marker = useRef<Element | undefined>(undefined);
  const grip = useRef({ gripX: 0, gripY: 0 });
  const pointer = useRef<PointerDrag | undefined>(undefined);
  const pending = useRef(false);

  const clearMark = useCallback((): void => {
    marker.current?.removeAttribute("data-drop-before");
    marker.current?.removeAttribute("data-drop-after");
    marker.current = undefined;
  }, []);
  const mark = useCallback(
    (windowId: string, x: number): Gap | undefined => {
      clearMark();
      const target = windows.list().find(({ openWindow }) => openWindow.windowId === windowId);
      if (!target || target.openWindow.window.closed) return undefined;
      const document = target.openWindow.window.document;
      const views = [...document.querySelectorAll<HTMLElement>("[data-session-view]")];
      const position = views.findIndex((node) => {
        const bounds = node.getBoundingClientRect();
        return x < bounds.left + bounds.width / 2;
      });
      let index = position < 0 ? views.length : position;
      if (windows.drag?.source === target.store) {
        const from = views.findIndex(
          (node) => node.dataset["sessionView"] === windows.drag?.view.id,
        );
        if (from >= 0 && index > from) index -= 1;
      }
      marker.current =
        (position < 0 ? views.at(-1) : views[position]) ??
        document.querySelector(".meridian-frame__screen") ??
        undefined;
      marker.current?.setAttribute(position < 0 ? "data-drop-after" : "data-drop-before", "");
      return { windowId, index };
    },
    [windows, clearMark],
  );

  // A window with the sessions list or Settings showing has no mounted session header.
  useEffect(() => {
    if (!native) return;
    const target = windows.list().find(({ store }) => store === frameStore);
    const windowId = target?.openWindow.windowId;
    if (!isConsoleWindowId(windowId)) return;
    const over = (event: DragEvent): void => {
      if (!windows.drag || !event.dataTransfer?.types.includes(VIEW_TYPE)) return;
      event.preventDefault();
      event.dataTransfer.dropEffect = "move";
      mark(windowId, event.clientX);
    };
    const drop = (event: DragEvent): void => {
      const drag = windows.drag;
      if (!drag || event.dataTransfer?.getData(VIEW_TYPE) !== drag.view.id) return;
      event.preventDefault();
      event.stopPropagation();
      windows.finishDrag(mark(windowId, event.clientX));
      clearMark();
    };
    const document = owner.document;
    document.addEventListener("dragover", over, true);
    document.addEventListener("dragleave", clearMark, true);
    document.addEventListener("drop", drop, true);
    return () => {
      document.removeEventListener("dragover", over, true);
      document.removeEventListener("dragleave", clearMark, true);
      document.removeEventListener("drop", drop, true);
    };
  }, [native, owner, frameStore, windows, mark, clearMark]);

  useEffect(
    () => () => {
      pointer.current = undefined;
      clearMark();
      if (windows.drag?.source === frameStore) windows.finishDrag();
    },
    [windows, frameStore, clearMark],
  );

  const fail = (failure: unknown): void => {
    recordRejectedRequest("app/useViewDrag", "move-window-failed", failure);
    clearMark();
    windows.finishDrag();
  };

  // Returning inside ends a cross-window gesture but its lookup can still be in
  // flight. Keep the slot with the owner and pick up only the latest move or
  // release after that lookup settles, even if the pointer crossed out again.
  const follow = async (): Promise<void> => {
    pending.current = true;
    try {
      while (pointer.current?.moved) {
        const gesture = pointer.current;
        gesture.moved = false;
        const drag = windows.drag;
        if (!drag || drag.source !== frameStore) return;
        try {
          const release = gesture.release;
          const placement = { ...gesture.grip, ...(release && { release }) };
          if (!track) return;
          const hit = await track({
            candidates: windows.viewDragCandidates(),
            ...placement,
            ...(drag.floating ? { moving: drag.floating } : {}),
          });
          if (pointer.current !== gesture || windows.drag !== drag) continue;
          if (!release && gesture.release) continue;
          let target: Gap | "desktop" | undefined;
          if (hit) {
            windows.dockView();
            target = mark(hit.windowId, hit.x);
          } else {
            clearMark();
            if (!drag.floating) {
              const moving = windows.floatView();
              if (!moving) return;
              await track({ candidates: [], moving, ...placement });
            }
            target = "desktop";
          }
          if (release && pointer.current === gesture && windows.drag === drag) {
            clearMark();
            windows.finishDrag(target);
            pointer.current = undefined;
          }
        } catch (error) {
          if (pointer.current === gesture && windows.drag === drag) fail(error);
        }
      }
    } finally {
      pending.current = false;
    }
  };

  const sample = (key: string, cancel?: () => void, release?: PointerDrag["release"]): void => {
    if (!pointer.current) {
      const view = frameStore.getState().layout.views.find((each) => each.id === key);
      if (!view) {
        cancel?.();
        return;
      }
      const gesture: PointerDrag = {
        grip: grip.current,
        moved: false,
        release: undefined,
      };
      windows.startDrag(frameStore, view, () => {
        if (pointer.current !== gesture) return;
        pointer.current = undefined;
        clearMark();
        cancel?.();
      });
      pointer.current = gesture;
    }
    const gesture = pointer.current;
    gesture.moved = true;
    gesture.release = release;
    if (!pending.current) void follow();
  };

  return {
    native,
    handle: (view) => (element) => {
      if (!element) return;
      element.draggable = true;
      element.dataset["dragView"] = view.id;
      return () => {
        element.removeAttribute("draggable");
        delete element.dataset["dragView"];
      };
    },
    events: {
      onPointerDownCapture: (event) => {
        if (pointer.current?.release && windows.drag?.source === frameStore) windows.finishDrag();
        const view = (event.target as Element).closest("[data-session-view]");
        if (!view) return;
        const bounds = view.getBoundingClientRect();
        // A torn-off view opens below its new window's caption. Native drag images
        // contain just the view, so their grip stays relative to the element.
        const inset = !native && bridge.app.drawsWindowTitle ? WINDOW_CAPTION_HEIGHT : 0;
        grip.current = {
          gripX: Math.round(event.clientX - bounds.left),
          gripY: Math.round(event.clientY - bounds.top) + inset,
        };
      },
      ...(native
        ? {
            onDragStart: (event: React.DragEvent<HTMLDivElement>) => {
              const handle = (event.target as HTMLElement).closest<HTMLElement>("[data-drag-view]");
              const element = handle?.closest<HTMLElement>("[data-session-view]");
              const view = frameStore
                .getState()
                .layout.views.find((each) => each.id === handle?.dataset["dragView"]);
              if (!element || !view) return;
              windows.startDrag(frameStore, view);
              event.dataTransfer.effectAllowed = "move";
              event.dataTransfer.setData(VIEW_TYPE, view.id);
              event.dataTransfer.setDragImage(element, grip.current.gripX, grip.current.gripY);
            },
            onDragEnd: (event: React.DragEvent<HTMLDivElement>) => {
              clearMark();
              if (windows.drag?.source !== frameStore) return;
              const outside =
                event.clientX < 0 ||
                event.clientX >= owner.innerWidth ||
                event.clientY < 0 ||
                event.clientY >= owner.innerHeight;
              try {
                windows.finishDrag(outside ? "desktop" : undefined);
              } catch (error) {
                fail(error);
              }
            },
          }
        : {}),
    },
    beyond: {
      contains: (x, y) => x < 0 || y < 0 || x >= owner.innerWidth || y >= owner.innerHeight,
      onMove: (key, cancel) => sample(key, cancel),
      onHover: (over) => {
        const gesture = pointer.current;
        if (over || !gesture) return;
        // A final hover exit is immediately followed by onDrop. Returning to
        // the source instead ends only the cross-window part of the reorder.
        queueMicrotask(() => {
          if (pointer.current !== gesture || gesture.release) return;
          pointer.current = undefined;
          clearMark();
          if (windows.drag?.source === frameStore) windows.finishDrag();
        });
      },
      onDrop: (key, release) => sample(key, undefined, release),
    },
  };
}

interface PointerDrag {
  readonly grip: { readonly gripX: number; readonly gripY: number };
  moved: boolean;
  release: { readonly x: number; readonly y: number } | undefined;
}

interface ViewDrag {
  readonly native: boolean;
  readonly handle: (view: SessionView) => (element: HTMLElement | null) => void;
  readonly events: React.HTMLAttributes<HTMLDivElement>;
  readonly beyond: ReorderDropBeyond<string>;
}

interface Gap {
  readonly windowId: string;
  readonly index: number;
}
