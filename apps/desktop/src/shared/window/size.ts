// Window measurements shared between the native frame and the renderer.

/** Height of the desktop title bar in device-independent pixels outside fullscreen. */
export const WINDOW_CAPTION_HEIGHT = 36;

/** A window's size, in CSS pixels. */
export interface WindowSize {
  readonly width: number;
  readonly height: number;
}

/** A pane's opening width and its own width floor, measured at the same text size. */
export interface PaneWindowSize {
  readonly width: number;
  readonly minimumWidth: number;
}

/** The sizes used before reveal. Pane windows share the console's height floor. */
export interface WindowDefaultSizes {
  readonly consoleFloor: WindowSize;
  readonly panes: Readonly<Record<string, PaneWindowSize>>;
}
