import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { RemotePageSource } from "#renderer/components/RemotePage/source.js";
import { useRemotePage } from "#renderer/services/daemon/preview/hooks/useRemotePage.js";
import {
  useCallback,
  useContext,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import type { PreviewPage } from "@ai-sidekicks/contracts/preview/methods";
import type {
  PreviewConditions,
  PreviewPlacement,
  PreviewPaneAction,
  PreviewPicture,
} from "#shared/preview.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import {
  PreviewKeyContext,
  useKeybindingSnapshot,
} from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { WhenClauseCache } from "#renderer/registries/commands/when-clause/cache.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { KeyboardHandback } from "../handback/keyboard.js";
import {
  composePreviewBindings,
  PREVIEW_ZOOM_KEYS,
  type PreviewBindingSource,
} from "../handback/chord/mirror.js";
import { usePageMotion } from "./usePageMotion.js";
import type { PageHost } from "../geometry/page-host.js";
import type { PreviewPaneActs } from "./usePreviewPaneActs.js";

/** The named native view for this pane. A release is scoped to the same window and page. */
export interface NativePage {
  readonly host: PageHost;
  /** Even a released tab has a pane rectangle. Restore only when someone can see it. */
  readonly showing: boolean;
  readonly remote: RemotePageSource | undefined;
  claimed(event: KeyboardEvent): boolean;
  readonly conditions: PreviewConditions | undefined;
  readonly picture: PreviewPicture | undefined;
  readonly root: React.RefObject<HTMLDivElement | null>;
  act(action: PreviewPaneAction["action"]): Promise<PreviewPicture | undefined>;
}

/** Publish both the full layout and the visible piece so a scrolled page isn't reflowed. */
export function useNativePage(
  bridge: PlatformBridge,
  paneId: string,
  sessionId: SessionId,
  page: PreviewPage | undefined,
  refuse: PreviewPaneActs["refuseLocally"],
): NativePage {
  const root = useRef<HTMLDivElement>(null);
  const { name: windowId, document } = useOwnerWindow();
  const [placed, setPlaced] = useState(false);
  const watchWindow = useCallback(
    (read: () => void) => {
      document.addEventListener("visibilitychange", read);
      return () => document.removeEventListener("visibilitychange", read);
    },
    [document],
  );
  const showing = useSyncExternalStore(watchWindow, () => !document.hidden) && placed;
  const context = useContext(PreviewKeyContext);
  const snapshot = useKeybindingSnapshot(keybindingOverrides);
  const { handback, mirror } = useMemo(() => {
    const keys: PreviewBindingSource[] = [];
    if (context && !snapshot.recording) {
      // Main must leave inactive shortcuts with the page. Declining after handback is too late.
      const clauses = new WhenClauseCache();
      for (const binding of snapshot.bindings) {
        if (!clauses.evaluate(binding.when, context)) continue;
        if (binding.local) {
          if (!binding.allowInTextInput) continue;
        } else {
          // Availability getters follow the last used window at dispatch time. Only the
          // declared scope can be evaluated ahead of time for this particular pane.
          const command = commandRegistry.get(binding.commandId);
          if (!command || !clauses.evaluate(command.when, context)) continue;
        }
        keys.push(binding);
      }
      for (const { key } of PREVIEW_ZOOM_KEYS) {
        keys.push({ chord: `$mod+${key}` });
      }
    }
    const installed = keys.map((binding) => binding.chord);
    return {
      handback: new KeyboardHandback({
        convention: HOST_KEYBOARD_CONVENTION,
        readInstalledChords: () => installed,
      }),
      mirror: composePreviewBindings(keys, HOST_KEYBOARD_CONVENTION),
    };
  }, [snapshot, context]);
  const pageId = page?.pageId;
  // A failed navigation hides the live page. Keeping the placement until the
  // tab itself is released preserves a sheet's native hold through recovery.
  const failed = page?.loadState.kind === "failed";
  const remote = useRemotePage(bridge, failed ? undefined : pageId, sessionId);
  const zoomFactor = page?.zoomFactor ?? 1;
  const captureZoom = remote ? zoomFactor : 1;
  const placement = useMemo(
    () => (pageId === undefined ? undefined : { windowId, paneId, pageId, sessionId }),
    [windowId, paneId, sessionId, pageId],
  );
  const act = useCallback(
    async (action: PreviewPaneAction["action"]) => {
      if (!placement) return undefined;
      if (remote) return action === "freeze" ? remote.capture(captureZoom) : undefined;
      return bridge.browser?.act({ ...placement, action });
    },
    [bridge, placement, remote, captureZoom],
  );
  const [active, setActive] = useState<PreviewConditions & PreviewPlacement>();
  useLayoutEffect(() => {
    if (!placement) return;
    return bridge.browser?.onConditions((next) => {
      if (
        next.sessionId === placement.sessionId &&
        next.pageId === placement.pageId &&
        next.paneId === placement.paneId &&
        next.windowId === placement.windowId
      )
        setActive(next);
    });
  }, [placement, bridge]);
  const conditions = active?.pageId === pageId ? active : undefined;
  const failure = useCallback(() => {
    refuse("preview-unavailable", "Couldn’t show this page in Preview.");
  }, [refuse]);
  useEffect(
    () => () => {
      void act("release").catch(failure);
    },
    [act, failure],
  );
  useLayoutEffect(() => {
    if (!placement) return;
    return bridge.browser?.onChord((input) => {
      if (
        input.bindingsId !== mirror.id ||
        input.sessionId !== sessionId ||
        input.windowId !== windowId ||
        input.paneId !== paneId ||
        input.pageId !== pageId ||
        !root.current
      )
        return;
      if (input.phase === "release") {
        handback.releaseChord(input, root.current);
        return;
      }
      const answer = handback.forwardChord(input, root.current, input.phase === "hold");
      if (answer.status === "refused")
        refuse("preview-unavailable", "Couldn’t send that shortcut to the window.");
    });
  }, [placement, bridge, handback, mirror, pageId, paneId, sessionId, windowId, refuse]);
  const { moved, picture } = usePageMotion(act, failure);
  const host = useMemo<PageHost>(() => {
    let published = false;
    return {
      transport: bridge.remote ? "screencast" : "browser",
      setRect: (sample) => {
        const { bounds, visible, rect } = sample;
        // A remote menu overlays the picture in the same document. Opening it
        // must not end the very stream that gave the menu its edit authority.
        setPlaced(visible || (bridge.remote !== undefined && sample.hiddenBecause === "occluded"));
        if (placement && bridge.browser) {
          if (!failed) moved(sample);
          const bindings = visible && !published ? mirror : undefined;
          published = visible;
          void bridge.browser
            .publishPaneRect({
              ...placement,
              bounds,
              visible: visible && !failed ? rect : null,
              zoomFactor,
              bindings,
            })
            .catch(() => {
              published = false;
              failure();
            });
        }
        return { status: "accepted" };
      },
    };
  }, [bridge, placement, zoomFactor, failure, mirror, moved, failed]);
  return useMemo(
    () => ({
      host,
      showing,
      act,
      root,
      conditions,
      picture,
      remote,
      claimed: (event: KeyboardEvent) => handback.decide(event).claimed,
    }),
    [host, showing, act, conditions, picture, remote, handback],
  );
}
