import { getWindow } from "@floating-ui/utils/dom";
import { useEffect, useState } from "react";

import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { TerminalColors } from "@ai-sidekicks/contracts/terminal";
import { RESOLVED_SCHEME_ATTRIBUTE, THEME_ATTRIBUTE } from "#shared/appearance.js";
import { formatPaintedHex } from "#shared/color.js";
import { THEME_PALETTES } from "#shared/theme/registry.js";
import { composeTerminalColors } from "#shared/theme/terminal-colors.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useRootFontSizePx } from "#renderer/hooks/useRootFontSizePx.js";
import { DARK_SCHEME_QUERY, readAppearance } from "#renderer/lib/appearance.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { ShellOutputSubject } from "#renderer/services/daemon/terminal/output.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { XtermTerminalAdapter } from "../../emulator/xterm/adapter.js";
import { terminalTheme } from "../../emulator/xterm/colors.js";
import { isLinkLoss } from "../link.js";

/** Repaint a visible shell in place. Only a holding pane reports the grid to the daemon. */
export function useShellAppearance(
  bridge: PlatformBridge,
  { sessionId, terminalId }: ShellOutputSubject,
  adapter: XtermTerminalAdapter | undefined,
  holdingSubscription: SubscriptionId | undefined,
): Refusal | undefined {
  const ownerWindow = useOwnerWindow();
  const rootPx = useRootFontSizePx();
  const [colors, setColors] = useState<TerminalColors>();
  const [refusal, setRefusal] = useState<Refusal>();
  useEffect(() => {
    if (!adapter) return;
    const root = ownerWindow.document.documentElement;
    const update = (): void => {
      const { theme, scheme } = readAppearance(ownerWindow);
      const accent = formatPaintedHex(THEME_PALETTES[theme].colors.accent[scheme]);
      const next = composeTerminalColors(theme, scheme);
      adapter.applyTheme(terminalTheme(next, accent));
      setColors(next);
    };
    const observer = new (getWindow(root).MutationObserver)(update);
    observer.observe(root, {
      attributes: true,
      attributeFilter: [THEME_ATTRIBUTE, RESOLVED_SCHEME_ATTRIBUTE],
    });
    const scheme = ownerWindow.matchMedia(DARK_SCHEME_QUERY);
    scheme.addEventListener("change", update);
    update();
    return () => {
      observer.disconnect();
      scheme.removeEventListener("change", update);
    };
  }, [adapter, ownerWindow]);

  useEffect(() => {
    if (!adapter || !holdingSubscription || !colors) return;
    let live = true;
    let reported: string | undefined;
    const stop = adapter.subscribeToGridSize(() => {
      const cellSize = adapter.cellSize;
      if (!cellSize) return;
      const key = String(cellSize.width) + "x" + String(cellSize.height);
      if (reported === key) return;
      reported = key;
      void callDaemon(bridge, "terminal.appearance.report", {
        source: "holdingPane",
        sessionId,
        terminalId,
        colors,
        cellSize,
      }).then((reply) => {
        if (live && reported === key) {
          setRefusal(
            reply.status === "refused" && !isLinkLoss(reply.refusal) ? reply.refusal : undefined,
          );
        }
      });
    });
    return () => {
      live = false;
      stop();
    };
  }, [adapter, bridge, colors, holdingSubscription, rootPx, sessionId, terminalId]);
  return holdingSubscription ? refusal : undefined;
}
