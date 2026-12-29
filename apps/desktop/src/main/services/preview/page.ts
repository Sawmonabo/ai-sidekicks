import {
  View,
  type BaseWindow,
  type Rectangle,
  type Session,
  type WebContents,
  type WebContentsView,
} from "electron";
import type {
  PreviewPageId,
  PreviewMarkSnapshotRequest,
} from "@ai-sidekicks/contracts/preview/methods";
import type {
  PreviewHiddenView,
  PreviewMenuTriggerSet,
} from "@ai-sidekicks/contracts/preview/page-host";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import { PageKeys } from "./keys.js";
import type { KeyboardInputRules } from "#shared/chord.js";
import type {
  PreviewChord,
  PreviewPlacement,
  PreviewConditions,
  PreviewPaneRect,
  PreviewPicture,
  PreviewBounds,
} from "#shared/preview.js";
import { createPreviewView, showSignInWindow } from "#main/windows/factory.js";
import type { MainDaemonClient } from "../daemon/client/process.js";
import { observeDock } from "./dock.js";
import { PageDebugger } from "./debugger.js";
import { type PageLinks, installPageMenu } from "./menu.js";

interface PageOptions {
  readonly menuTriggers: PreviewMenuTriggerSet;
  readonly links: PageLinks;
  readonly keyboard: KeyboardInputRules;
  readonly pageId: PreviewPageId;
  readonly sessionId: SessionId | undefined;
  readonly sessionPages: () => readonly PageDebugger[];
  readonly partition: Session;
  readonly client: () => MainDaemonClient | undefined;
  readonly onFailure: (message: string) => void;
  readonly onClosed: () => void;
  readonly onConditions: (reading: PreviewPlacement & PreviewConditions) => void;
  readonly onChord: (chord: PreviewChord) => void;
}

interface Placement {
  readonly window: BaseWindow;
  readonly document: WebContents;
  readonly address: PreviewPaneRect;
}

/** A persistent page can move between console windows without losing its target. */
export class HostedPage {
  readonly #options: PageOptions;
  readonly #clip = new View();
  readonly #view: WebContentsView;
  /** The view can clear this reference before the page's destruction listener runs. */
  readonly contents: WebContents;
  readonly debugger: PageDebugger;
  #placement: Placement | undefined;
  #signIn: BaseWindow | undefined;
  #streamedSignIn = false;
  #closed = false;
  #frozen = false;
  #motion = false;
  #marking = false;
  #capture = 0;
  #visibilityRevision = 0;
  #attended = false;
  #downloads = 0;
  #dock: Rectangle | undefined;
  #stopDock: (() => void) | undefined;
  #detached = false;
  readonly #keys: PageKeys;
  #inputGeneration = 0;
  readonly ready: Promise<void>;

  readonly #visibilityChanged = (): void => {
    if (this.#attended !== this.#inUse()) this.reportVisibility();
  };

  public constructor(options: PageOptions) {
    this.#options = options;
    this.#keys = new PageKeys(options.keyboard);
    const { sessionId, pageId, partition, client, onFailure } = options;
    this.#view = createPreviewView(partition);
    const contents = this.#view.webContents;
    this.contents = contents;
    this.debugger = new PageDebugger({
      contents,
      pageId,
      sessionId,
      sessionPages: options.sessionPages,
      client,
      onFailure,
      menuTriggers: options.menuTriggers,
      prepareStream: (width, height) => {
        const current = this.#view.getBounds();
        // A new page can be opened remotely before the first local placement.
        if (!this.#placement && (!current.width || !current.height)) {
          this.#view.setBounds({ x: 0, y: 0, width, height });
        }
      },
      bounds: () => this.#pageBounds(),
      onConditions: () => this.#conditions(),
    });
    contents.setWindowOpenHandler(({ url }) => {
      if (sessionId !== undefined && allowedAddress(url)) {
        void client()
          ?.call("preview.page.open", { sessionId, target: { kind: "address", address: url } })
          .catch(() => {
            onFailure("Couldn’t open the new Preview page.");
          });
      }
      return { action: "deny" };
    });
    const allowNavigation = (event: Electron.Event<{ url: string }>): void => {
      if (!allowedAddress(event.url)) event.preventDefault();
    };
    contents.on("will-navigate", allowNavigation);
    contents.on("will-redirect", allowNavigation);
    contents.on("will-attach-webview", (event) => {
      event.preventDefault();
    });
    const invalidateCapture = (): void => {
      if (this.#marking) this.#capture++;
    };
    const localInput = (): void => {
      invalidateCapture();
      this.#inputGeneration++;
      if (!this.debugger.localInput()) return;
      void client()
        ?.call("preview.page.localInput.report", { pageId })
        .catch(() => {
          onFailure("Couldn’t report the local page input.");
        });
    };
    const invalidateInput = (): void => {
      this.#inputGeneration++;
      this.#keys.cancelHold();
    };
    contents.on("blur", invalidateInput);
    contents.on("did-start-navigation", invalidateInput);
    contents.on("did-start-navigation", invalidateCapture);
    contents.on("did-redirect-navigation", invalidateCapture);
    contents.on("did-frame-navigate", invalidateCapture);
    contents.on("did-navigate-in-page", invalidateCapture);
    contents.debugger.on("detach", invalidateCapture);
    contents.on("before-mouse-event", (_event, input) => {
      if (this.debugger.triggers.mouse(input)) localInput();
    });
    contents.on("before-input-event", (event, input) => {
      if (this.debugger.triggers.key(input)) localInput();
      const address = this.#placement?.address;
      if (!address || !address.visible || this.#frozen || input.isComposing) return;
      const { windowId, paneId, sessionId, pageId: activePageId } = address;
      const target = { windowId, paneId, sessionId, pageId: activePageId };
      if (input.type === "keyUp") {
        const up = this.#keys.release(input);
        if (up) options.onChord({ ...target, ...up, phase: "release" });
        return;
      }
      if (input.type !== "keyDown") return;
      const answer = this.#keys.claim(input);
      if (!answer) return;
      event.preventDefault();
      if (answer === "inspect") {
        if (!input.isAutoRepeat) this.toggleTools();
        return;
      }
      const chord: PreviewChord = {
        ...target,
        ...answer.press,
        phase: answer.action === "hold" ? "hold" : "press",
      };
      if (answer.action === "yield-to-copy") {
        if (!input.isAutoRepeat) void this.#copyOrForward(chord);
        return;
      }
      options.onChord(chord);
    });
    contents.on("devtools-opened", () => {
      const tools = contents.devToolsWebContents;
      if (!tools) return;
      this.#keys.listenToTools(tools, () => this.toggleTools());
      if (this.#detached) return;
      this.#stopDock?.();
      this.#stopDock = observeDock(
        tools,
        (bounds) => {
          this.#dock = bounds;
          this.debugger.refit();
        },
        () => {
          if (this.#closed || !contents.isDevToolsOpened()) return;
          this.#detached = true;
          onFailure("Couldn’t measure the docked tools. Opening them in a separate window.");
          contents.closeDevTools();
          contents.openDevTools({ mode: "detach" });
        },
      );
    });
    contents.on("devtools-closed", () => {
      this.#stopDock?.();
      this.#stopDock = undefined;
      this.#dock = undefined;
      if (!this.#closed) this.debugger.refit();
    });
    contents.once("destroyed", () => {
      if (this.#closed) return;
      this.close();
      options.onClosed();
    });
    installPageMenu(
      contents,
      options.links,
      (params) => {
        const result = this.debugger.triggers.menu(params);
        if (result) {
          const { messageId, ...menu } = result;
          void client()
            ?.call("preview.page.menu.report", { pageId, messageId, menu })
            .catch(() => {
              onFailure("Couldn’t send the Preview menu.");
            });
        }
        return result !== undefined || this.#streamedSignIn;
      },
      onFailure,
      sessionId === undefined
        ? undefined
        : (kind) => {
            void client()
              ?.call("preview.page.navigate", { pageId, sessionId, to: { kind } })
              .catch(() => {
                onFailure("Couldn’t navigate this page.");
              });
          },
    );
    this.ready = contents.loadURL("about:blank");
  }

  public get sessionId(): SessionId | undefined {
    return this.#options.sessionId;
  }
  public get pageId(): PreviewPageId {
    return this.#options.pageId;
  }

  public get streamedSignIn(): boolean {
    return this.#streamedSignIn;
  }

  /** The page stays blank until the service owns its debugger and origin history. */
  public prepareSignIn(streamed: boolean): void {
    this.#streamedSignIn = streamed;
    if (streamed) return;
    if (this.#signIn !== undefined) {
      this.#signIn.focus();
      return;
    }
    const owner = showSignInWindow(this.#view);
    this.#signIn = owner;
    owner.once("closed", () => {
      if (this.#closed) return;
      this.#signIn = undefined;
      this.close();
      this.#options.onClosed();
    });
  }

  public belongsTo({ windowId, paneId }: { windowId: string; paneId: string }): boolean {
    return (
      this.#placement?.address.windowId === windowId && this.#placement.address.paneId === paneId
    );
  }

  async #copyOrForward(chord: PreviewChord): Promise<void> {
    const generation = this.#inputGeneration;
    const { contents } = this;
    const copy = await pageMayHaveSelection(contents);
    if (
      generation !== this.#inputGeneration ||
      this.#closed ||
      this.#frozen ||
      !this.belongsTo(chord) ||
      !this.#placement?.address.visible ||
      contents.isDestroyed() ||
      !contents.isFocused()
    ) {
      return;
    }
    if (copy) contents.copy();
    else this.#options.onChord(chord);
  }

  #pageBounds(): Rectangle {
    const { width, height } = this.#view.getBounds();
    const dock = this.#dock;
    if (!dock) return { x: 0, y: 0, width, height };
    const x = Math.max(0, Math.min(width - 1, dock.x));
    const y = Math.max(0, Math.min(height - 1, dock.y));
    return {
      x,
      y,
      width: Math.min(width - x, dock.width),
      height: Math.min(height - y, dock.height),
    };
  }

  #conditions(): void {
    if (!this.#placement) return;
    const { windowId, paneId, sessionId, pageId } = this.#placement.address;
    this.#options.onConditions({
      windowId,
      paneId,
      sessionId,
      pageId,
      ...this.debugger.conditions,
    });
  }

  #inUse(): boolean {
    if (this.#downloads || this.#marking) return true;
    const placement = this.#placement;
    return (
      !!placement &&
      placement.address.visible !== null &&
      !placement.window.isDestroyed() &&
      placement.window.isVisible() &&
      !placement.window.isMinimized()
    );
  }

  /** A surviving target sends its current state again after reconnecting. */
  public reportVisibility(): void {
    if (this.#closed || !this.sessionId) return;
    this.#attended = this.#inUse();
    const revision = ++this.#visibilityRevision;
    const targetId = this.debugger.targetId;
    if (!targetId) return;
    void this.#options
      .client()
      ?.call("preview.page.target.report", {
        pageId: this.pageId,
        targetId,
        visibility: { revision, inUse: this.#attended },
      })
      .catch(() => {
        this.#options.onFailure("Couldn’t report whether the Preview page is in use.");
      });
  }

  /** Recheck in main, synchronously with disposal, including changes still in transit. */
  public canRelease(expected: PreviewHiddenView): boolean {
    return (
      expected.targetId === this.debugger.targetId &&
      expected.revision === this.#visibilityRevision &&
      !this.#inUse()
    );
  }

  /** Keep the original debugger through the transfer's last report. */
  public holdDownload(): () => void {
    this.#downloads++;
    this.#visibilityChanged();
    return () => {
      this.#downloads--;
      this.#visibilityChanged();
    };
  }

  public place(placement: Placement): void {
    const { window, document, address } = placement;
    if (this.#placement?.window !== window || !this.belongsTo(address)) {
      this.release();
      this.#clip.addChildView(this.#view);
      window.contentView.addChildView(this.#clip);
      window.once("closed", this.release);
      window.on("show", this.#visibilityChanged);
      window.on("hide", this.#visibilityChanged);
      window.on("minimize", this.#visibilityChanged);
      window.on("restore", this.#visibilityChanged);
      document.once("render-process-gone", this.release);
      document.once("did-start-navigation", this.release);
      document.once("destroyed", this.release);
    }
    this.#placement = placement;
    this.#visibilityChanged();
    if (address.bindings) {
      this.#inputGeneration++;
      this.#keys.update(address.bindings);
      this.#conditions();
    }
    if (this.#motion && this.#frozen) return;
    const factor = document.getZoomFactor();
    const clip = rounded(address.visible ?? address.bounds, factor);
    const bounds = rounded(address.bounds, factor);
    this.#clip.setVisible(address.visible !== null && !this.#frozen);
    this.#clip.setBounds(clip);
    const priorBounds = this.#view.getBounds();
    const resized = priorBounds.width !== bounds.width || priorBounds.height !== bounds.height;
    if (this.#marking && (resized || this.contents.getZoomFactor() !== address.zoomFactor))
      this.#capture++;
    this.#view.setBounds({ ...bounds, x: bounds.x - clip.x, y: bounds.y - clip.y });
    this.#view.setVisible(address.visible !== null && !this.#frozen);
    if (this.contents.getZoomFactor() !== address.zoomFactor)
      this.contents.setZoomFactor(address.zoomFactor);
    if (resized) this.debugger.refit();
  }

  public readonly release = (): void => {
    const prior = this.#placement;
    if (!prior) return;
    this.#placement = undefined;
    this.#inputGeneration++;
    this.#keys.update(undefined);
    this.#motion = false;
    this.#marking = false;
    this.#capture++;
    this.#frozen = false;
    const { window, document } = prior;
    window.off("closed", this.release);
    window.off("show", this.#visibilityChanged);
    window.off("hide", this.#visibilityChanged);
    window.off("minimize", this.#visibilityChanged);
    window.off("restore", this.#visibilityChanged);
    this.#visibilityChanged();
    document.off("render-process-gone", this.release);
    document.off("did-start-navigation", this.release);
    document.off("destroyed", this.release);
    if (!window.isDestroyed()) window.contentView.removeChildView(this.#clip);
    this.#clip.removeChildView(this.#view);
    if (!this.contents.isDestroyed()) this.#view.setVisible(false);
  };

  public toggleTools(): void {
    if (this.contents.isDevToolsOpened()) this.contents.closeDevTools();
    else this.contents.openDevTools({ mode: this.#detached ? "detach" : "bottom" });
  }

  public async capture(forMarks: boolean): Promise<PreviewPicture | undefined> {
    if (!forMarks && (this.#frozen || this.#marking)) return undefined;
    this.#motion = !forMarks;
    const placement = this.#placement;
    if (!placement || this.#closed || placement.address.visible === null) return undefined;
    this.#marking = forMarks;
    this.#visibilityChanged();
    const sequence = ++this.#capture;
    const dock = this.#dock;
    const tools = dock === undefined ? undefined : this.contents.devToolsWebContents;
    const part = this.#pageBounds();
    const bounds = this.#view.getBounds();
    const fitted = forMarks ? this.debugger.fitted : undefined;
    const zoom = this.contents.getZoomFactor();
    const { sessionId, pageId } = this.#options;
    const client = this.#options.client();
    const width = fitted?.width ?? part.width / zoom;
    const height = fitted?.height ?? part.height / zoom;
    const current = (): boolean => {
      if (sequence !== this.#capture || this.#placement?.window !== placement.window) return false;
      if (!forMarks) return true;
      const latest = this.debugger.fitted;
      const size = this.#view.getBounds();
      return (
        client === this.#options.client() &&
        !this.contents.isLoadingMainFrame() &&
        this.#placement.address.visible !== null &&
        zoom === this.contents.getZoomFactor() &&
        fitted?.width === latest?.width &&
        fitted?.height === latest?.height &&
        fitted?.scale === latest?.scale &&
        this.#dock === dock &&
        size.width === bounds.width &&
        size.height === bounds.height
      );
    };
    const view = forMarks ? await markView(this.contents) : undefined;
    if (!current() || (forMarks && !view)) return undefined;
    // capturePage uses coordinates relative to the inspected contents. Its dock and
    // any unused space around an emulated viewport are outside the marks image.
    const crop = fitted && {
      x: 0,
      y: 0,
      width: Math.max(1, Math.round(fitted.width * fitted.scale)),
      height: Math.max(1, Math.round(fitted.height * fitted.scale)),
    };
    const [page, inspector] = await Promise.all([
      this.contents.capturePage(crop),
      tools?.capturePage().catch((error: unknown) => {
        if (!forMarks) throw error;
        this.#options.onFailure("Couldn’t capture the page’s developer tools.");
        return undefined;
      }),
    ]);
    if (!current()) return undefined;
    if (page.isEmpty()) throw new Error("The page hasn’t painted yet.");
    const image = page.toPNG();
    // Keep watching the same placement through the service's element read. A
    // motion still has no snapshot and never enters the attachment turn.
    let snapshot: PreviewPicture["snapshot"];
    if (view) {
      if (sessionId === undefined || !client) return undefined;
      snapshot = await client.call("preview.mark.snapshot", {
        sessionId,
        pageId,
        source: { kind: "desktop", loaderId: view.loaderId },
        viewport: { x: view.pageX, y: view.pageY, width, height },
      } satisfies PreviewMarkSnapshotRequest);
      if (!current()) return undefined;
    }
    const docked =
      inspector !== undefined &&
      !inspector.isEmpty() &&
      (part.height < bounds.height || part.width < bounds.width);
    const viewport = {
      x: part.x / bounds.width,
      y: part.y / bounds.height,
      width: part.width / bounds.width,
      height: part.height / bounds.height,
    };
    this.hold(!forMarks);
    return {
      image,
      width,
      height,
      ...(snapshot ? { snapshot } : {}),
      page: crop
        ? { ...viewport, width: crop.width / bounds.width, height: crop.height / bounds.height }
        : viewport,
      ...(docked ? { tools: { image: inspector.toPNG(), bounds: inspectorBounds(viewport) } } : {}),
    };
  }

  public hold(motion = false): void {
    this.#inputGeneration++;
    this.#capture++;
    this.#motion = motion;
    this.#marking = !motion;
    this.#visibilityChanged();
    this.#frozen = true;
    this.#view.setVisible(false);
    this.#clip.setVisible(false);
  }

  /** A completed drag must never resume a page held for marking. */
  public resumeMotion(): void {
    if (this.#motion) this.resume();
  }

  public resume(): void {
    this.#motion = false;
    this.#marking = false;
    this.#capture++;
    this.#frozen = false;
    if (this.#placement) this.place(this.#placement);
  }

  public close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.release();
    this.#stopDock?.();
    this.debugger.disconnect();
    if (this.#signIn && !this.#signIn.isDestroyed()) this.#signIn.destroy();
    if (!this.contents.isDestroyed()) this.contents.close({ waitForBeforeUnload: false });
  }
}

// Read the loader from the inspected main frame. The page URL cannot distinguish a reload.
async function markView(
  contents: WebContents,
): Promise<{ loaderId: string; pageX: number; pageY: number } | undefined> {
  if (contents.isLoadingMainFrame() || !contents.debugger.isAttached()) return undefined;
  const [frames, metrics] = (await Promise.all([
    contents.debugger.sendCommand("Page.getFrameTree"),
    contents.debugger.sendCommand("Page.getLayoutMetrics"),
  ])) as [
    { frameTree: { frame: { loaderId: unknown } } },
    { cssVisualViewport: { pageX: unknown; pageY: unknown } },
  ];
  const { loaderId } = frames.frameTree.frame;
  const { pageX, pageY } = metrics.cssVisualViewport;
  if (
    typeof loaderId !== "string" ||
    !loaderId ||
    typeof pageX !== "number" ||
    typeof pageY !== "number"
  )
    return undefined;
  return { loaderId, pageX, pageY };
}

// The console's selection cannot answer for a page. Only an explicit empty selection may
// trigger an interrupt. Never ask the page's scripts for the answer or transfer selected text.
const READ_SELECTION = `(() => {
  if (!document.hasFocus()) return true;
  let field = document.activeElement;
  while (field?.shadowRoot?.activeElement) field = field.shadowRoot.activeElement;
  if (field instanceof HTMLInputElement || field instanceof HTMLTextAreaElement) {
    return field.selectionStart === null || field.selectionStart !== field.selectionEnd;
  }
  return document.getSelection()?.isCollapsed !== true;
})()`;

async function pageMayHaveSelection(contents: WebContents): Promise<boolean> {
  // An unresponsive page must neither delay a copy indefinitely nor run an interrupt later.
  let expire: ReturnType<typeof setTimeout> | undefined;
  try {
    if (contents.focusedFrame !== contents.mainFrame || contents.isLoadingMainFrame()) return true;
    const timeout = new Promise<boolean>((resolve) => {
      expire = setTimeout(() => resolve(true), 500);
    });
    const reading: unknown = await Promise.race([
      contents.executeJavaScriptInIsolatedWorld(1001, [{ code: READ_SELECTION }]),
      timeout,
    ]);
    return (
      reading !== false || contents.isDestroyed() || contents.focusedFrame !== contents.mainFrame
    );
  } catch {
    return true;
  } finally {
    clearTimeout(expire);
  }
}

function inspectorBounds(page: PreviewBounds): PreviewBounds {
  if (page.x > 0) return { x: 0, y: 0, width: page.x, height: 1 };
  if (page.width < 1 && page.height >= page.width)
    return { x: page.width, y: 0, width: 1 - page.width, height: 1 };
  return { x: 0, y: page.height, width: 1, height: 1 - page.height };
}

function rounded(bounds: PreviewBounds, scale: number): Rectangle {
  const x = Math.round(bounds.x * scale);
  const y = Math.round(bounds.y * scale);
  return {
    x,
    y,
    width: Math.max(1, Math.round((bounds.x + bounds.width) * scale) - x),
    height: Math.max(1, Math.round((bounds.y + bounds.height) * scale) - y),
  };
}

function allowedAddress(address: string): boolean {
  const parsed = URL.parse(address);
  return parsed !== null && webAddressFault(parsed) === null;
}
