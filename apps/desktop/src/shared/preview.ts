import type { PreviewMarkSnapshotResponse } from "@ai-sidekicks/contracts/preview/methods";
import type { ChordPress } from "./chord.js";

/** One visible console pane and its current native page. Ids are owned by different layers. */
export interface PreviewPlacement {
  readonly windowId: string;
  readonly paneId: string;
  readonly sessionId: string;
  readonly pageId: string;
}

/** A viewport rectangle before main converts it into the native window's units. */
export interface PreviewBounds {
  readonly x: number;
  readonly y: number;
  readonly width: number;
  readonly height: number;
}

/** A native page only needs the shortcut's routing, never a command or a key pattern. */
export const PREVIEW_KEY_ACTIONS = ["forward", "hold", "inspect", "yield-to-copy"] as const;

/** The effective set at publication, including an empty set while recording a shortcut. */
export interface PreviewBindings {
  readonly id: string;
  readonly keys: readonly {
    readonly press: ChordPress;
    readonly action: (typeof PREVIEW_KEY_ACTIONS)[number];
  }[];
}

/** A hidden pane releases its native placement. A clipped one keeps the full page size. */
export interface PreviewPaneRect extends PreviewPlacement {
  readonly bounds: PreviewBounds;
  readonly bindings?: PreviewBindings | undefined;
  readonly visible: PreviewBounds | null;
  readonly zoomFactor: number;
}

/** Only the visible page can take these actions, never a console document. */
export const PREVIEW_PANE_ACTIONS = [
  "focus",
  "inspect",
  "fill",
  "freeze",
  "motion",
  "resumeMotion",
  "hold",
  "resume",
  "release",
] as const;

/** The placement identifies the page and the window in which the person acted. */
export interface PreviewPaneAction extends PreviewPlacement {
  readonly action: (typeof PREVIEW_PANE_ACTIONS)[number];
}

/** The two frozen images stay separate. The tools picture is never a marks attachment. */
export interface PreviewPicture {
  /** Only a picture frozen for marks has a matching set of hit targets. */
  readonly snapshot?: PreviewMarkSnapshotResponse;
  readonly image: Uint8Array;
  readonly width: number;
  readonly height: number;
  readonly page: PreviewBounds;
  readonly tools?: {
    readonly image: Uint8Array;
    readonly bounds: PreviewBounds;
  };
}

/** The local browser bridge owns placement, focus and captures. Navigation belongs to the service. */
export interface BrowserPlacementBridge {
  publishPaneRect(rect: PreviewPaneRect): Promise<void>;
  act(request: PreviewPaneAction): Promise<PreviewPicture | undefined>;
}

/** Only claimed application keys are handed back to the console. */
export interface PreviewChord extends PreviewPlacement {
  readonly bindingsId: string;
  readonly phase: "press" | "hold" | "release";
  readonly repeat: boolean;
  readonly key: string;
  readonly code: string;
  readonly ctrlKey: boolean;
  readonly metaKey: boolean;
  readonly altKey: boolean;
  readonly shiftKey: boolean;
  readonly isComposing: boolean;
}

/** A page's temporary viewport and network settings, kept until their debugger session leaves. */
export interface PreviewConditions {
  readonly size?: { readonly width: number; readonly height: number };
  readonly offline: boolean;
}
