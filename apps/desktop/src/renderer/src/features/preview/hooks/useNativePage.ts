import { useState, useLayoutEffect, useRef, useCallback, useEffect, useMemo } from "react";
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
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
import { INSPECT_COMMAND_ID } from "../contributions/keybindings.js";
import { KeyboardHandback, resolvePlatformModifier } from "../handback/keyboard.js";
import {
  ChordMirrorPublication,
  composeChordMirrorKey,
  readChordMirrorKey,
} from "../handback/chord/mirror.js";
import { usePageMotion } from "./usePageMotion.js";
import type { PageHost } from "../geometry/page-host.js";
import type { PreviewPaneActs } from "./usePreviewPaneActs.js";

/** The named native view for this pane. A release is scoped to the same window and page. */
export interface NativePage {
  readonly host: PageHost;
  readonly conditions: PreviewConditions | undefined;
  readonly picture: PreviewPicture | undefined;
  readonly root: React.RefObject<HTMLDivElement | null>;
  act(action: PreviewPaneAction["action"]): Promise<PreviewPicture | undefined>;
}

/** Publish both the full layout and the visible piece so a scrolled page isn't reflowed. */
export function useNativePage(
  bridge: PlatformBridge,
  paneId: string,
  sessionId: string,
  page: PreviewPage | undefined,
  refuse: PreviewPaneActs["refuseLocally"],
): NativePage {
  const root = useRef<HTMLDivElement>(null);
  const windowId = useOwnerWindow().name;
  const snapshot = useKeybindingSnapshot(keybindingOverrides);
  const { handback, mirror, inspect } = useMemo(() => {
    const keys = snapshot.recording ? [] : snapshot.bindings;
    const inspect = keys
      .filter((binding) => binding.commandId === INSPECT_COMMAND_ID)
      .map((binding) => resolvePlatformModifier(binding.chord, HOST_KEYBOARD_CONVENTION));
    const installed = keys
      .filter((binding) => binding.local === undefined || binding.allowInTextInput)
      .map((binding) => binding.chord);
    if (!snapshot.recording) installed.push("$mod+Equal", "$mod+Minus", "$mod+Digit0");
    const handback = new KeyboardHandback({
      convention: HOST_KEYBOARD_CONVENTION,
      readInstalledChords: () => installed,
    });
    const mirror = composeChordMirrorKey(
      handback
        .mirrorChords()
        ?.map((chord) => resolvePlatformModifier(chord, HOST_KEYBOARD_CONVENTION)),
    );
    return { handback, mirror, inspect };
  }, [snapshot]);
  const pageId = page?.pageId;
  const zoomFactor = page?.zoomFactor ?? 1;
  const placement = useMemo(
    () => (pageId === undefined ? undefined : { windowId, paneId, pageId, sessionId }),
    [windowId, paneId, sessionId, pageId],
  );
  const act = useCallback(
    async (action: PreviewPaneAction["action"]) => {
      if (!placement) return undefined;
      return bridge.browser.act({ ...placement, action });
    },
    [bridge, placement],
  );
  const [active, setActive] = useState<PreviewConditions & PreviewPlacement>();
  useLayoutEffect(() => {
    if (!placement) return;
    return bridge.browser.onConditions((next) => {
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
  useEffect(() => {
    if (!placement) return;
    return bridge.browser.onChord((input) => {
      if (
        input.sessionId !== sessionId ||
        input.windowId !== windowId ||
        input.paneId !== paneId ||
        input.pageId !== pageId ||
        !root.current
      )
        return;
      const answer = handback.forwardChord(input, root.current);
      if (answer.status === "refused")
        refuse("preview-unavailable", "Couldn’t send that shortcut to the window.");
    });
  }, [placement, bridge, handback, pageId, paneId, sessionId, windowId, refuse]);
  const { moved, picture } = usePageMotion(act, failure);
  const host = useMemo<PageHost>(() => {
    const sent = new ChordMirrorPublication();
    const projection = `${mirror}|${composeChordMirrorKey(inspect)}`;
    return {
      transport: "browser",
      setRect: (sample) => {
        const { bounds, visible, rect } = sample;
        if (placement) {
          moved(sample);
          const bindings = sent.needsPublication(projection)
            ? { chords: readChordMirrorKey(mirror), inspect }
            : undefined;
          sent.recordPublication(projection);
          void bridge.browser
            .publishPaneRect({
              ...placement,
              bounds,
              visible: visible ? rect : null,
              zoomFactor,
              bindings,
            })
            .catch(failure);
        }
        return { status: "accepted" };
      },
    };
  }, [bridge, placement, zoomFactor, failure, mirror, inspect, moved]);
  return useMemo(
    () => ({ host, act, root, conditions, picture }),
    [host, act, conditions, picture],
  );
}
