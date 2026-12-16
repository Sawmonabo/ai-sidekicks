import {
  View,
  type BaseWindow,
  type Rectangle,
  type Session,
  type WebContents,
  type WebContentsView,
} from "electron";
import type { PreviewInputMessageId, PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import { PageKeys } from "./keys.js";
import type {
  PreviewChord,
  PreviewPaneRect,
  PreviewPicture,
  PreviewBounds,
} from "#shared/preview.js";
import { createPreviewView, showSignInWindow } from "#main/windows/factory.js";
import type { MainDaemonClient } from "../daemon/client/process.js";
import { PageDebugger } from "./debugger.js";
import { installPageMenu } from "./menu.js";

interface PageOptions {
  readonly pageId: PreviewPageId;
  readonly sessionId: SessionId | undefined;
  readonly partition: Session;
  readonly client: () => MainDaemonClient | undefined;
  readonly onFailure: (message: string) => void;
  readonly onClosed: () => void;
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
  readonly debugger: PageDebugger;
  #placement: Placement | undefined;
  #signIn: BaseWindow | undefined;
  #relayed: PreviewInputMessageId | undefined;
  #closed = false;
  #frozen = false;
  #capture = 0;
  readonly #keys = new PageKeys();
  readonly ready: Promise<void>;

  public constructor(options: PageOptions) {
    this.#options = options;
    const { sessionId, pageId, partition, client, onFailure } = options;
    this.#view = createPreviewView(partition);
    const contents = this.#view.webContents;
    this.debugger = new PageDebugger({
      contents,
      pageId,
      client,
      onFailure,
      bounds: () => this.#view.getBounds(),
      onInput: (id) => {
        this.#relayed = String(id) as PreviewInputMessageId;
      },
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
    const localInput = (): void => {
      if (!this.#relayed) return;
      this.#relayed = undefined;
      void client()
        ?.call("preview.page.localInput.report", { pageId })
        .catch(() => {
          onFailure("Couldn’t report the local page input.");
        });
    };
    contents.on("before-mouse-event", (_event, input) => {
      if (input.type === "mouseDown") localInput();
    });
    contents.on("before-input-event", (event, input) => {
      if (input.type !== "keyDown") return;
      localInput();
      const address = this.#placement?.address;
      if (!address || input.isComposing) return;
      const answer = this.#keys.claim(input);
      if (!answer) return;
      event.preventDefault();
      if (answer === "inspect") {
        if (!input.isAutoRepeat) this.toggleTools();
        return;
      }
      const { windowId, paneId, sessionId, pageId: activePageId } = address;
      options.onChord({ windowId, paneId, sessionId, pageId: activePageId, ...answer });
    });
    contents.on("devtools-opened", () => {
      const tools = contents.devToolsWebContents;
      if (tools)
        this.#keys.listenToTools(tools, () => {
          this.toggleTools();
        });
    });
    contents.once("destroyed", () => {
      if (this.#closed) return;
      this.close();
      options.onClosed();
    });
    installPageMenu(
      contents,
      () => this.#relayed !== undefined,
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
  public get contents(): WebContents {
    return this.#view.webContents;
  }
  public get relayed(): PreviewInputMessageId | undefined {
    return this.#relayed;
  }

  public async signIn(origin: string): Promise<void> {
    await this.ready;
    await this.contents.loadURL(origin);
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

  public place(placement: Placement): void {
    const { window, document, address } = placement;
    if (this.#placement?.window !== window) {
      this.release();
      this.#clip.addChildView(this.#view);
      window.contentView.addChildView(this.#clip);
      window.once("closed", this.release);
      document.once("render-process-gone", this.release);
      document.once("did-start-navigation", this.release);
      document.once("destroyed", this.release);
    }
    this.#placement = placement;
    if (address.bindings) this.#keys.update(address.bindings);
    const factor = document.getZoomFactor();
    const clip = rounded(address.visible ?? address.bounds, factor);
    const bounds = rounded(address.bounds, factor);
    this.#clip.setVisible(address.visible !== null && !this.#frozen);
    this.#clip.setBounds(clip);
    this.#view.setBounds({ ...bounds, x: bounds.x - clip.x, y: bounds.y - clip.y });
    this.#view.setVisible(address.visible !== null && !this.#frozen);
    if (this.contents.getZoomFactor() !== address.zoomFactor)
      this.contents.setZoomFactor(address.zoomFactor);
    this.debugger.refit();
  }

  public readonly release = (): void => {
    const prior = this.#placement;
    if (!prior) return;
    this.#placement = undefined;
    this.#capture++;
    this.#frozen = false;
    const { window, document } = prior;
    window.off("closed", this.release);
    document.off("render-process-gone", this.release);
    document.off("did-start-navigation", this.release);
    document.off("destroyed", this.release);
    if (!window.isDestroyed()) window.contentView.removeChildView(this.#clip);
    this.#clip.removeChildView(this.#view);
    if (!this.contents.isDestroyed()) this.#view.setVisible(false);
  };

  public toggleTools(): void {
    if (this.contents.isDevToolsOpened()) this.contents.closeDevTools();
    else this.contents.openDevTools({ mode: "bottom" });
  }

  public async capture(forMarks: boolean): Promise<PreviewPicture | undefined> {
    const sequence = ++this.#capture;
    const placement = this.#placement;
    if (!placement || this.#closed || placement.address.visible === null) return undefined;
    const tools = this.contents.devToolsWebContents;
    const [page, inspector] = await Promise.all([
      this.contents.capturePage(),
      tools?.capturePage().catch((error: unknown) => {
        if (!forMarks) throw error;
        this.#options.onFailure("Couldn’t capture the page’s developer tools.");
        return undefined;
      }),
    ]);
    if (sequence !== this.#capture || this.#placement?.window !== placement.window)
      return undefined;
    if (page.isEmpty()) throw new Error("The page hasn’t painted yet.");
    const size = page.getSize();
    const bounds = this.#view.getBounds();
    const zoom = this.contents.getZoomFactor();
    const image = page.toPNG();
    const docked =
      inspector !== undefined &&
      !inspector.isEmpty() &&
      (size.height < bounds.height || size.width < bounds.width);
    const viewport = {
      x: 0,
      y: 0,
      width: size.width / bounds.width,
      height: size.height / bounds.height,
    };
    this.hold();
    return {
      image,
      width: size.width / zoom,
      height: size.height / zoom,
      page: viewport,
      ...(docked ? { tools: inspector.toPNG() } : {}),
    };
  }

  public hold(): void {
    this.#frozen = true;
    this.#view.setVisible(false);
    this.#clip.setVisible(false);
  }

  public resume(): void {
    this.#capture++;
    this.#frozen = false;
    if (this.#placement) this.place(this.#placement);
  }

  public close(): void {
    if (this.#closed) return;
    this.#closed = true;
    this.release();
    this.debugger.disconnect();
    if (this.#signIn && !this.#signIn.isDestroyed()) this.#signIn.destroy();
    if (!this.contents.isDestroyed()) this.contents.close({ waitForBeforeUnload: false });
  }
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
