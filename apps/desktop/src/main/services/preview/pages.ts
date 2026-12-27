import { randomUUID } from "node:crypto";
import type { Session } from "electron";
import type { PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type { PreviewMenuTriggerSet } from "@ai-sidekicks/contracts/preview/page-host";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { OpenWindows } from "#main/windows/registry.js";
import type { KeyboardInputRules } from "#shared/chord.js";
import type {
  BrowserPlacementBridge,
  PreviewPaneAction,
  PreviewPaneRect,
  PreviewPicture,
} from "#shared/preview.js";
import type { DaemonLink } from "../daemon/link/status.js";
import type { MainDaemonClient } from "../daemon/client/process.js";
import type { PageHostRequest, PageHostReply } from "../daemon/client/messages.js";
import { cookiesOf, openPartition, forgetSavedSites, writeCookies } from "./partition.js";
import { stageDownload } from "./download.js";
import type { CopyLink } from "./menu.js";
import { HostedPage } from "./page.js";

interface PageOptions {
  readonly menuTriggers: PreviewMenuTriggerSet;
  readonly copyLink: CopyLink;
  readonly keyboard: KeyboardInputRules;
  readonly link: DaemonLink;
  readonly windows: Pick<
    OpenWindows,
    "windowWithId" | "documentOfWindow" | "forwardPreviewChord" | "forwardPreviewConditions"
  >;
  readonly onFailure: (message: string) => void;
}

/** Desktop page lifetime follows the session. Moving a pane or losing a renderer only hides
 * the view. Only the private client-helper channel can create pages or access site data. */
export class PreviewPages implements BrowserPlacementBridge {
  readonly #pages = new Map<string, HostedPage>();
  readonly #options: PageOptions;
  // One partition per main process. A reconnect replaces only its transport.
  readonly #partitionId = randomUUID();
  #partition: Session | undefined;
  #client: MainDaemonClient | undefined;
  #epoch = 0;
  #rememberSiteData: boolean | undefined;
  #settingsRevision = 0;
  #folder: string | undefined;
  public constructor(options: PageOptions) {
    this.#options = options;
    options.link.subscribe(({ connection }) => {
      const client = connection.kind === "connected" ? options.link.client : undefined;
      if (this.#client === client) return;
      const epoch = ++this.#epoch;
      if (this.#client) {
        this.#client = undefined;
        for (const page of this.#pages.values()) {
          if (page.sessionId === undefined) this.#discard(page);
          else page.debugger.disconnect();
        }
      }
      if (!client) return;
      this.#client = client;
      void this.#connect(client, epoch).catch(() => {
        if (epoch === this.#epoch)
          options.onFailure("Couldn’t connect Preview to the background service.");
      });
    });
  }

  async #connect(client: MainDaemonClient, epoch: number): Promise<void> {
    this.#folder = undefined;
    if (!this.#partition) {
      const partition = await openPartition(client);
      if (epoch !== this.#epoch) return;
      this.#partition = partition;
      partition.on("will-download", (event, item, contents) => {
        const page = [...this.#pages.values()].find((current) => current.contents === contents);
        if (!page) {
          event.preventDefault();
          return;
        }
        const messageId = page.debugger.relayed;
        if (messageId === undefined && page.streamedSignIn) {
          event.preventDefault();
          return;
        }
        if (messageId === undefined) {
          item.once("done", page.holdDownload());
          item.setSaveDialogOptions({ title: "Save download", defaultPath: item.getFilename() });
          return;
        }
        if (!this.#client || !this.#folder) {
          event.preventDefault();
          return;
        }
        stageDownload(item, {
          release: page.holdDownload(),
          client: this.#client,
          folder: this.#folder,
          pageId: page.pageId,
          messageId,
          signal: page.debugger.transferSignal,
          onFailure: this.#options.onFailure,
        });
      });
    }
    const { folder } = await client.call("preview.page.stagingFolder.read", {
      partitionId: this.#partitionId,
    });
    if (epoch !== this.#epoch) return;
    this.#folder = folder;
    for (const page of this.#pages.values()) {
      void this.#report(page, client).catch(() => {
        if (epoch === this.#epoch && this.#pages.get(page.pageId) === page) {
          this.#options.onFailure("Couldn’t reconnect an open Preview page.");
        }
      });
    }
  }

  async #report(page: HostedPage, client: MainDaemonClient): Promise<void> {
    const targetId = await page.debugger.attach();
    if (this.#client !== client || this.#pages.get(page.pageId) !== page) return;
    await client.call("preview.page.target.report", { pageId: page.pageId, targetId });
    if (this.#client === client) page.reportVisibility();
  }

  /** The launch partition stays in use until quit, even if the preference changes. */
  public setRememberSiteData(enabled: boolean): void {
    this.#settingsRevision++;
    this.#rememberSiteData = enabled;
  }

  /** Saving is reversible. An idle update may still be canceled or the installer may refuse. */
  public async carry(): Promise<void> {
    const client = this.#client;
    if (!client || !this.#partition?.isPersistent()) return;
    const epoch = this.#epoch;
    const revision = this.#settingsRevision;
    const { settings } = await client.call("machine.settings.read", {});
    if (epoch !== this.#epoch) throw new Error("Preview disconnected while saving.");
    if (revision === this.#settingsRevision) this.setRememberSiteData(settings.rememberSiteData);
    if (this.#rememberSiteData) await client.call("preview.page.siteData.carry", {});
  }

  /** Only after the windows agree to quit or the installer accepts the handoff. */
  public async close(): Promise<void> {
    if (this.#partition && (this.#rememberSiteData === false || !this.#partition.isPersistent()))
      await forgetSavedSites();
  }

  public async answer(request: PageHostRequest): Promise<PageHostReply> {
    const partition = this.#partition;
    const client = this.#client;
    if (!partition || !client) throw new Error("Preview is not connected.");
    switch (request.method) {
      case "preview.page.chromium.read":
        return {
          source: "desktop",
          version: process.versions.chrome,
          fetchedAt: null,
          cannotStart: null,
        };
      case "preview.page.view.open": {
        const { pageId, sessionId } = request.params;
        const page = this.#open(partition, pageId, sessionId);
        try {
          await page.ready;
          return { pageId, targetId: await page.debugger.attach() };
        } catch (error) {
          this.#discard(page);
          throw error;
        }
      }
      case "preview.page.view.close": {
        const {
          page: { pageId, sessionId },
          ifHidden,
        } = request.params;
        const page = this.#pages.get(pageId);
        if (page && page.sessionId !== sessionId)
          throw new Error("That Preview page belongs to another session.");
        if (page && ifHidden && (sessionId === undefined || !page.canRelease(ifHidden))) {
          page.reportVisibility();
          return { closed: false };
        }
        if (page) this.#discard(page);
        return { closed: true };
      }
      case "preview.signInPage.open": {
        const { pageId, streamed } = request.params;
        const page = this.#open(partition, pageId, undefined);
        try {
          await page.ready;
          await this.#report(page, client);
          if (this.#client !== client || this.#pages.get(pageId) !== page)
            throw new Error("The sign-in page closed.");
          // The service attaches the redirect observer before the first navigation.
          page.prepareSignIn(streamed);
          return { received: true };
        } catch (error) {
          this.#discard(page);
          throw error;
        }
      }
      case "preview.page.edit": {
        const page = this.#pages.get(request.params.pageId);
        if (!page) throw new Error("The Preview page closed.");
        await page.debugger.triggers.edit(request.params);
        return { applied: true };
      }
      case "preview.page.debugger.send": {
        const page = this.#pages.get(request.params.pageId);
        if (!page) throw new Error("The Preview page closed.");
        page.debugger.dispatch(
          request.params.message,
          request.params.inputId,
          request.params.viewportInput === true,
        );
        return { received: true };
      }
      case "preview.page.cookie.list":
        return { cookies: await cookiesOf(partition, request.params.domain) };
      case "preview.page.cookie.update":
        return { written: await writeCookies(partition, request.params.cookies) };
      case "preview.page.cookie.clear": {
        const domain = request.params.domain.replace(/^\./u, "");
        await partition.clearData({
          origins: [`https://${domain}`, `http://${domain}`],
          dataTypes: ["cookies"],
        });
        return { cleared: true };
      }
      case "preview.page.siteData.clear": {
        const { origins } = request.params;
        await partition.clearData(
          origins === undefined
            ? undefined
            : { origins, originMatchingMode: "origin-in-all-contexts" },
        );
        return { cleared: true };
      }
      default:
        throw new Error("That request is outside the local page host.");
    }
  }

  #discard(page: HostedPage): void {
    if (this.#pages.get(page.pageId) === page) this.#pages.delete(page.pageId);
    page.close();
  }

  #open(partition: Session, pageId: PreviewPageId, sessionId: SessionId | undefined): HostedPage {
    const prior = this.#pages.get(pageId);
    if (prior) {
      if (prior.sessionId !== sessionId)
        throw new Error("That Preview page belongs to another session.");
      return prior;
    }
    const { onFailure } = this.#options;
    const page = new HostedPage({
      menuTriggers: this.#options.menuTriggers,
      copyLink: this.#options.copyLink,
      keyboard: this.#options.keyboard,
      client: () => this.#client,
      sessionPages: () =>
        [...this.#pages.values()]
          .filter((view) =>
            sessionId === undefined ? view.pageId === pageId : view.sessionId === sessionId,
          )
          .map((view) => view.debugger),
      onConditions: (reading) => {
        this.#options.windows.forwardPreviewConditions(reading);
      },
      onChord: (chord) => {
        this.#options.windows.forwardPreviewChord(chord);
      },
      partition,
      pageId,
      sessionId,
      onFailure,
      onClosed: () => {
        this.#pages.delete(pageId);
        const close =
          sessionId === undefined
            ? this.#client?.call("preview.signInPage.close", { pageId })
            : this.#client?.call("preview.page.close", { sessionId, pageId });
        void close?.catch(() => {
          onFailure("Couldn’t close a Preview page in the background service.");
        });
      },
    });
    this.#pages.set(pageId, page);
    return page;
  }

  public async publishPaneRect(address: PreviewPaneRect): Promise<void> {
    const { pageId, windowId, sessionId } = address;
    const page = this.#pages.get(pageId);
    if (!page || page.sessionId !== sessionId) return;
    if (address.visible === null && !page.belongsTo(address)) return;
    const { windows } = this.#options;
    const window = windows.windowWithId(windowId);
    const document = windows.documentOfWindow(windowId);
    if (!window || !document || window.isDestroyed() || document.isDestroyed()) return;
    for (const other of this.#pages.values()) {
      if (other !== page && other.belongsTo(address)) other.release();
    }
    page.place({ window, document, address });
  }

  public async act(request: PreviewPaneAction): Promise<PreviewPicture | undefined> {
    const page = this.#pages.get(request.pageId);
    if (!page || page.sessionId !== request.sessionId || !page.belongsTo(request)) return undefined;
    switch (request.action) {
      case "focus":
        page.contents.focus();
        break;
      case "inspect":
        page.toggleTools();
        break;
      case "fill":
        await page.debugger.fill();
        break;
      case "freeze":
      case "motion":
        return page.capture(request.action === "freeze");
      case "hold":
        page.hold();
        break;
      case "resumeMotion":
        page.resumeMotion();
        break;
      case "resume":
        page.resume();
        break;
      case "release":
        page.release();
        break;
    }
    return undefined;
  }
}
