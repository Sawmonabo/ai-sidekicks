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
  const native = bridge.app.usesNativeViewDrag === true;
  const marker = useRef<Element | undefined>(undefined);
  const grip = useRef({ gripX: 0, gripY: 0 });
  const generation = useRef(0);
  const pending = useRef<Promise<Gap | "desktop" | undefined> | undefined>(undefined);
  const landing = useRef<Gap | "desktop" | undefined>(undefined);
  const active = useRef(false);
  const moved = useRef(false);

  const clearMark = useCallback((): void => {
    marker.current?.removeAttribute("data-drop-before");
    marker.current?.removeAttribute("data-drop-after");
    marker.current = undefined;
  }, []);
  const mark = useCallback(
    (windowId: string, x: number): Gap | undefined => {
      clearMark();
      const target = windows.list().find(({ openWindow }) => openWindow.windowId === windowId);
      if (!target) return undefined;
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
      generation.current += 1;
      clearMark();
      if (windows.drag?.source === frameStore) windows.finishDrag();
    },
    [windows, frameStore, clearMark],
  );

  const track = async (version: number): Promise<Gap | "desktop" | undefined> => {
    const drag = windows.drag;
    if (!drag) return undefined;
    const candidates = windows
      .list()
      .flatMap(({ store, openWindow }) =>
        store !== frameStore &&
        isConsoleWindowId(openWindow.windowId) &&
        openWindow.windowId !== drag.floating
          ? [openWindow.windowId]
          : [],
      );
    const hit = await bridge.window.trackViewDrag({
      candidates,
      ...grip.current,
      ...(drag.floating ? { moving: drag.floating } : {}),
    });
    if (generation.current !== version || windows.drag !== drag) return undefined;
    if (hit) {
      windows.dockView();
      return mark(hit.windowId, hit.x);
    }
    clearMark();
    if (!drag.floating) {
      const moving = windows.floatView();
      if (moving) await bridge.window.trackViewDrag({ candidates: [], moving, ...grip.current });
    }
    return "desktop";
  };

  const fail = (failure: unknown): undefined => {
    recordRejectedRequest("app/useViewDrag", "move-window-failed", failure);
    clearMark();
    windows.finishDrag();
    return undefined;
  };

  return {
    native,
    handle: (view) => (element) => {
      if (!element) return;
      element.draggable = true;
      element.dataset["dragView"] = view.id;
    },
    events: {
      onPointerDownCapture: (event) => {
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
      contains: (x, y) => {
        if (x >= 0 && y >= 0 && x < owner.innerWidth && y < owner.innerHeight) return false;
        if (!active.current) {
          const lifted = owner.document.querySelector<HTMLElement>(
            "[data-session-view][data-reorder-lifted]",
          );
          const view = frameStore
            .getState()
            .layout.views.find((each) => each.id === lifted?.dataset["sessionView"]);
          if (!view) return false;
          windows.startDrag(frameStore, view);
          active.current = true;
        }
        // Keep one hit test in flight. The next one samples the newest system cursor.
        moved.current = true;
        if (!pending.current) {
          const version = ++generation.current;
          const follow = async (): Promise<Gap | "desktop" | undefined> => {
            let target: Gap | "desktop" | undefined;
            while (moved.current && version === generation.current) {
              moved.current = false;
              target = await track(version);
            }
            return target;
          };
          pending.current = follow()
            .catch(fail)
            .finally(() => {
              if (version === generation.current) pending.current = undefined;
            });
          void pending.current.then((target) => {
            if (version === generation.current) landing.current = target;
          });
        }
        return true;
      },
      onHover: (over) => {
        if (over) return;
        // The reorder delivers its final hover exit immediately before the drop.
        queueMicrotask(() => {
          if (!active.current) return;
          generation.current += 1;
          pending.current = undefined;
          landing.current = undefined;
          active.current = false;
          clearMark();
          if (windows.drag?.source === frameStore) windows.finishDrag();
        });
      },
      onDrop: () => {
        active.current = false;
        const drag = windows.drag;
        void (pending.current ?? Promise.resolve(landing.current))
          .then((target) => {
            clearMark();
            if (windows.drag === drag) windows.finishDrag(target);
          })
          .catch(fail);
      },
    },
  };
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
