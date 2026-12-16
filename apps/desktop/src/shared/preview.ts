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

/** A hidden pane releases its native placement. A clipped one keeps the full page size. */
export interface PreviewPaneRect extends PreviewPlacement {
  readonly bounds: PreviewBounds;
  readonly bindings?:
    | { readonly chords: readonly string[]; readonly inspect: readonly string[] }
    | undefined;
  readonly visible: PreviewBounds | null;
  readonly zoomFactor: number;
}

/** Only the visible page can take these actions, never a console document. */
export interface PreviewPaneAction extends PreviewPlacement {
  readonly action:
    | "stop"
    | "focus"
    | "inspect"
    | "fill"
    | "freeze"
    | "motion"
    | "resumeMotion"
    | "hold"
    | "resume"
    | "release";
}

/** The two frozen images stay separate. The tools picture is never a marks attachment. */
export interface PreviewPicture {
  readonly image: Uint8Array;
  readonly width: number;
  readonly height: number;
  readonly page: PreviewBounds;
  readonly tools?: Uint8Array;
}

/** The local browser bridge owns placement, focus and captures. Navigation belongs to the service. */
export interface BrowserPlacementBridge {
  publishPaneRect(rect: PreviewPaneRect): Promise<void>;
  act(request: PreviewPaneAction): Promise<PreviewPicture | undefined>;
}

/** Only claimed application keys are handed back to the console. */
export interface PreviewChord extends PreviewPlacement {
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

/** The window side also hears application keys that reached the native page. */
export interface BrowserBridge extends BrowserPlacementBridge {
  onConditions(listener: (reading: PreviewPlacement & PreviewConditions) => void): () => void;
  onChord(listener: (chord: PreviewChord) => void): () => void;
}
