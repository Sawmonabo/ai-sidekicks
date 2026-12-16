import { PREVIEW_ZOOM_FACTORS } from "@ai-sidekicks/contracts/preview/methods";
import * as z from "zod/mini";
import { BRIDGE_CHANNELS } from "#shared/bridge-channels.js";
import type {
  BrowserPlacementBridge,
  PreviewPaneAction,
  PreviewPaneRect,
} from "#shared/preview.js";
import type { ChannelAnswer, WindowHandlerContext } from "./window.js";

const placement = {
  windowId: z.string(),
  paneId: z.string(),
  sessionId: z.string(),
  pageId: z.string(),
};

const bounds = z.strictObject({
  x: z.number(),
  y: z.number(),
  width: z.number().check(z.nonnegative()),
  height: z.number().check(z.nonnegative()),
});
const paneRect: z.ZodMiniType<PreviewPaneRect> = z.strictObject({
  ...placement,
  bounds,
  visible: z.nullable(bounds),
  bindings: z.optional(
    z.strictObject({ chords: z.array(z.string()), inspect: z.array(z.string()) }),
  ),
  zoomFactor: z.literal(PREVIEW_ZOOM_FACTORS),
});
const paneAction: z.ZodMiniType<PreviewPaneAction> = z.strictObject({
  ...placement,
  action: z.enum([
    "stop",
    "focus",
    "inspect",
    "fill",
    "freeze",
    "motion",
    "resumeMotion",
    "hold",
    "resume",
    "release",
  ]),
});

/** Main checks the caller before placing any native view or handing a captured image to it. */
export function browserAnswers(
  browser: BrowserPlacementBridge,
  windows: WindowHandlerContext["openWindows"],
): Readonly<
  Record<
    typeof BRIDGE_CHANNELS.publishPaneRect | typeof BRIDGE_CHANNELS.actOnPreview,
    ChannelAnswer
  >
> {
  return {
    [BRIDGE_CHANNELS.publishPaneRect]: (event, request) => {
      if (!windows.isConsoleDocument(event.sender))
        throw new Error("Only the console can place a page.");
      return browser.publishPaneRect(paneRect.parse(request));
    },
    [BRIDGE_CHANNELS.actOnPreview]: (event, request) => {
      if (!windows.isConsoleDocument(event.sender))
        throw new Error("Only the console can act on a page.");
      return browser.act(paneAction.parse(request));
    },
  };
}
