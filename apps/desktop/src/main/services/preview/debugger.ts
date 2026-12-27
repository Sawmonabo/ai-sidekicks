import { randomUUID } from "node:crypto";
import type { Rectangle, WebContents } from "electron";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import type { PreviewInputMessageId, PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type {
  PreviewDebuggerTargetId,
  PreviewMenuTriggerSet,
} from "@ai-sidekicks/contracts/preview/page-host";
import type { PreviewConditions } from "#shared/preview.js";
import { fittedInput, MenuTriggers } from "./triggers.js";
import { describeFailure } from "#shared/failure-message.js";
import type { MainDaemonClient } from "../daemon/client/process.js";

type Params = Record<string, unknown>;
interface Command {
  readonly id: number;
  readonly method: string;
  readonly params?: Params;
  readonly sessionId?: string;
}

interface Emulation {
  readonly asked: Params;
  readonly session: string;
  scale: number;
}

interface BrowserSession {
  discover: boolean;
  automatic: boolean;
  readonly attaching: Set<PageDebugger>;
}

interface Attachment {
  readonly client: PageDebugger;
  readonly epoch: number;
  readonly parent: string | undefined;
  readonly automatic: boolean;
  readonly child: Params | undefined;
  waiting: boolean;
  stream?: Params;
  readonly emulation: Set<
    "Emulation.setFocusEmulationEnabled" | "Page.setInterceptFileChooserDialog"
  >;
}

function browserSession(): BrowserSession {
  return { discover: false, automatic: false, attaching: new Set() };
}

const CHILD_TYPES = ["iframe", "worker"] as const;

// The debugger's filter uses the first matching entry. Never widen an iframe-only
// subscription or let an empty filter reach the console or service workers.
function includesTarget(filter: unknown, type: string): boolean {
  if (filter === undefined) return true;
  if (!Array.isArray(filter)) return false;
  for (const entry of filter as unknown[]) {
    if (!entry || typeof entry !== "object") return false;
    if (!("type" in entry) || entry.type === type)
      return !("exclude" in entry) || entry.exclude === false;
  }
  return false;
}

interface DebuggerOptions {
  readonly menuTriggers: PreviewMenuTriggerSet;
  readonly prepareStream: (width: number, height: number) => void;
  readonly sessionId: SessionId | undefined;
  readonly sessionPages: () => readonly PageDebugger[];
  readonly contents: WebContents;
  readonly pageId: PreviewPageId;
  readonly client: () => MainDaemonClient | undefined;
  readonly bounds: () => Rectangle;
  readonly onConditions: () => void;
  readonly onFailure: (message: string) => void;
}

/** One in-process debugger, attached only to its isolated page. Every session must have been
 * created here against this same target before it may carry a command. */
export class PageDebugger {
  public readonly triggers: MenuTriggers;
  readonly #options: DebuggerOptions;
  readonly #sessions = new Map<string, Attachment>();
  readonly #browserId = randomUUID();
  readonly #browsers = new Map<string | undefined, BrowserSession>([[undefined, browserSession()]]);
  #description: { title: string; url: string } | undefined;
  #target: PreviewDebuggerTargetId | undefined;
  #held: Emulation | undefined;
  readonly #offline = new Set<string>();
  #outstanding = 0;
  readonly #pending: { message: string; bytes: number }[] = [];
  #sending = false;
  #epoch = 0;
  #inputCount = 0;
  #transfers = new AbortController();
  #relayed: PreviewInputMessageId | null | undefined;

  public constructor(options: DebuggerOptions) {
    this.#options = options;
    this.triggers = new MenuTriggers(options.contents, options.menuTriggers);
    const channel = options.contents.debugger;
    channel.on("message", (_event, method, params: Params, sessionId) => {
      if (method === "Target.detachedFromTarget") {
        const detached = String(params["sessionId"]);
        const attachment = this.#sessions.get(detached);
        if (attachment && (attachment.child ? attachment.parent === sessionId : !sessionId))
          this.#retire(detached, attachment);
        return;
      }
      // A native attach on the page debugger also emits a root event. Only the
      // accepted attach reply establishes its owner. Never relay unrelated events.
      if (!sessionId) return;
      if (
        method === "Page.fileChooserOpened" &&
        (this.#relayed === null || this.#relayed === undefined)
      )
        return;
      const parent = this.#sessions.get(sessionId);
      if (!parent || parent.epoch !== parent.client.#epoch) return;
      if (method === "Target.attachedToTarget") {
        const info = params["targetInfo"] as Params;
        const child = params["sessionId"];
        if (
          !info ||
          typeof child !== "string" ||
          !CHILD_TYPES.some((type) => type === info["type"])
        )
          return;
        this.#sessions.set(child, {
          client: parent.client,
          epoch: parent.epoch,
          parent: sessionId,
          child: info,
          automatic: true,
          waiting: params["waitingForDebugger"] === true,
          emulation: new Set(),
        });
      } else if (method.startsWith("Target.") || method.startsWith("Browser.")) return;
      parent.client.#report({ method, params, sessionId });
    });
    channel.on("detach", () => this.#reset());
    options.contents.on("page-title-updated", (_event, title) => this.#refresh(title));
    options.contents.on("did-navigate", () => this.#refresh());
    options.contents.on("did-navigate-in-page", () => this.#refresh());
  }

  #retire(id: string, attachment: Attachment): void {
    this.#sessions.delete(id);
    if (
      attachment.stream &&
      !this.#options.contents.isDestroyed() &&
      ![...this.#sessions.values()].some((session) => session.stream)
    )
      this.#options.contents.setBackgroundThrottling(true);
    for (const [child, item] of this.#sessions)
      if (item.parent === id && item.child) this.#retire(child, item);
    if (this.#offline.delete(id)) this.#options.onConditions();
    if (this.#held?.session === id) this.#setHeld(undefined);
    if (!attachment.child && this.#target !== undefined) {
      // A sibling page client cannot see this client's root detach event.
      for (const [session, current] of this.#sessions) {
        if (current.child || current.epoch !== current.client.#epoch) continue;
        if (current.stream) {
          void this.#options.contents.debugger
            .sendCommand("Page.startScreencast", current.stream, session)
            .catch(() => this.#options.onFailure("Couldn’t resume the Preview picture."));
        }
        for (const method of current.emulation) {
          void this.#options.contents.debugger
            .sendCommand(method, { enabled: true }, session)
            .catch(() => {
              if (this.#sessions.get(session) === current && current.emulation.has(method))
                this.#options.onFailure("Couldn’t restore the Preview page settings.");
            });
        }
      }
    }
    if (attachment.epoch !== attachment.client.#epoch) return;
    attachment.client.#report({
      method: "Target.detachedFromTarget",
      sessionId: attachment.parent,
      params: { sessionId: id },
    });
  }

  #reset(): void {
    this.#epoch++;
    this.triggers.reset();
    this.#inputCount = 0;
    this.#relayed = undefined;
    this.#transfers.abort();
    this.#transfers = new AbortController();
    this.#pending.length = 0;
    this.#outstanding = 0;
    const targetId = this.#target;
    this.#target = undefined;
    this.#description = undefined;
    for (const [id, item] of this.#sessions) this.#retire(id, item);
    for (const page of this.#options.client() ? this.#options.sessionPages() : []) {
      for (const [id, item] of page.#sessions) {
        if (item.client === this && !item.child) {
          void page
            .#detach(id, item)
            .catch(() => this.#options.onFailure("Couldn’t detach from a Preview page."));
        }
      }
      if (targetId) page.#announce("Target.targetDestroyed", { targetId });
    }
    this.#browsers.clear();
    this.#browsers.set(undefined, browserSession());
  }

  #info(): Params {
    return {
      targetId: this.#target,
      type: "page",
      ...this.#description,
      attached: this.#sessions.size > 0,
      canAccessOpener: false,
    };
  }

  #refresh(newTitle?: string): void {
    const { contents, sessionPages } = this.#options;
    if (!this.#target || contents.isDestroyed()) return;
    const title = newTitle ?? contents.getTitle();
    const address = URL.parse(contents.getURL());
    if (address) {
      address.username = "";
      address.password = "";
    }
    const url = address?.href ?? "";
    if (this.#description && title === this.#description.title && url === this.#description.url)
      return;
    const first = this.#description === undefined;
    this.#description = { title, url };
    const targetInfo = this.#info();
    for (const page of sessionPages()) {
      page.#announce(first ? "Target.targetCreated" : "Target.targetInfoChanged", { targetInfo });
      if (first) {
        for (const [sessionId, browser] of page.#browsers)
          if (browser.automatic)
            void page
              .#autoAttach(this, sessionId, browser)
              .catch(() => page.#options.onFailure("Couldn’t attach to a new Preview page."));
      }
    }
  }

  #announce(method: string, params: Params): void {
    for (const [sessionId, browser] of this.#browsers) {
      if (browser.discover) this.#report({ method, params, sessionId });
    }
  }

  public get targetId(): PreviewDebuggerTargetId | undefined {
    return this.#target;
  }

  public async attach(): Promise<PreviewDebuggerTargetId> {
    const channel = this.#options.contents.debugger;
    if (this.#target !== undefined && channel.isAttached()) return this.#target;
    if (!channel.isAttached()) channel.attach();
    const epoch = this.#epoch;
    const { targetInfo } = (await channel.sendCommand("Target.getTargetInfo")) as {
      targetInfo: { targetId: PreviewDebuggerTargetId };
    };
    if (epoch !== this.#epoch || !channel.isAttached())
      throw new Error("This Preview connection ended.");
    this.#target = targetInfo.targetId;
    this.#refresh();
    return this.#target;
  }

  public disconnect(): void {
    const { contents } = this.#options;
    if (!contents.isDestroyed() && contents.debugger.isAttached()) {
      // Queue releases on the same channel before detaching the whole debugger.
      for (const [id, item] of this.#sessions) {
        if (item.waiting) {
          void contents.debugger
            .sendCommand("Runtime.runIfWaitingForDebugger", {}, id)
            .catch(() => {
              if (this.#sessions.get(id) === item)
                this.#options.onFailure("Couldn’t resume a Preview worker.");
            });
        }
      }
    }
    this.#reset();
    if (!contents.isDestroyed() && contents.debugger.isAttached()) contents.debugger.detach();
  }

  public dispatch(
    message: string,
    inputId: PreviewInputMessageId | undefined,
    viewport: boolean,
  ): void {
    const command = JSON.parse(message) as Command;
    const { id, sessionId } = command;
    const reply = sessionId === undefined ? { id } : { id, sessionId };
    const epoch = this.#epoch;
    void this.#execute(command, inputId, viewport).then(
      (result: unknown) => {
        if (this.#epoch === epoch) this.#report({ ...reply, result: result ?? {} });
      },
      (error: unknown) => {
        if (this.#epoch === epoch)
          this.#report({ ...reply, error: { code: -32000, message: describeFailure(error) } });
      },
    );
  }

  async #attach(
    client: PageDebugger,
    parent: string | undefined,
    browser: BrowserSession,
    automatic: boolean,
  ): Promise<{ sessionId: string }> {
    const targetId = this.#target;
    const epoch = this.#epoch;
    if (!targetId) throw new Error("This page is not attached.");
    const channel = this.#options.contents.debugger;
    const result = (await channel.sendCommand("Target.attachToTarget", {
      targetId,
      flatten: true,
    })) as { sessionId: string };
    if (
      epoch !== this.#epoch ||
      targetId !== this.#target ||
      client.#browsers.get(parent) !== browser ||
      (automatic && !browser.automatic)
    ) {
      if (channel.isAttached()) await channel.sendCommand("Target.detachFromTarget", result);
      throw new Error("This Preview attachment ended.");
    }
    this.#sessions.set(result.sessionId, {
      client,
      epoch: client.#epoch,
      parent,
      automatic,
      child: undefined,
      waiting: false,
      emulation: new Set(),
    });
    client.#report({
      method: "Target.attachedToTarget",
      sessionId: parent,
      params: {
        targetInfo: this.#info(),
        sessionId: result.sessionId,
        waitingForDebugger: false,
      },
    });
    return result;
  }

  async #autoAttach(
    page: PageDebugger,
    parent: string | undefined,
    browser: BrowserSession,
  ): Promise<void> {
    if (
      browser.attaching.has(page) ||
      [...page.#sessions.values()].some(
        (item) => item.client === this && item.parent === parent && item.automatic && !item.child,
      )
    )
      return;
    browser.attaching.add(page);
    try {
      await page.#attach(this, parent, browser, true);
    } finally {
      browser.attaching.delete(page);
    }
  }

  async #resumeChildren(parent: string): Promise<void> {
    for (const [id, item] of this.#sessions) {
      if (item.parent !== parent || !item.child) continue;
      await this.#resumeChildren(id);
      if (item.waiting && this.#sessions.get(id) === item) {
        await this.#options.contents.debugger.sendCommand(
          "Runtime.runIfWaitingForDebugger",
          {},
          id,
        );
        item.waiting = false;
      }
    }
  }

  async #detach(id: string, item: Attachment): Promise<void> {
    await this.#resumeChildren(id);
    const channel = this.#options.contents.debugger;
    const session = item.child ? item.parent : undefined;
    if (this.#sessions.get(id) !== item) return;
    if (item.waiting) await channel.sendCommand("Runtime.runIfWaitingForDebugger", {}, id);
    await channel.sendCommand("Target.detachFromTarget", { sessionId: id }, session);
    if (this.#sessions.get(id) === item) this.#retire(id, item);
  }

  #targets(): readonly PageDebugger[] {
    return this.#options.sessionPages().filter((page) => page.#target !== undefined);
  }

  #targetPage(targetId: unknown): PageDebugger {
    const page = this.#targets().find((item) => item.#target === targetId);
    if (!page) throw new Error("That page is outside this Preview session.");
    return page;
  }

  async #detachPages(parent: string | undefined, automaticOnly: boolean): Promise<void> {
    for (const page of this.#targets()) {
      for (const [id, item] of page.#sessions) {
        if (
          item.client === this &&
          !item.child &&
          item.parent === parent &&
          (!automaticOnly || item.automatic)
        )
          await page.#detach(id, item);
      }
    }
  }

  async #browserCommand(
    browser: BrowserSession,
    { method, params = {}, sessionId }: Command,
  ): Promise<unknown> {
    const { contents, sessionId: owner, client } = this.#options;
    const child = params["sessionId"];
    // Root commands never enumerate the native debugger’s application-wide targets.
    switch (method) {
      case "Target.getTargets":
        return {
          targetInfos: includesTarget(params["filter"], "page")
            ? this.#targets().map((page) => page.#info())
            : [],
        };
      case "Target.getTargetInfo":
        return { targetInfo: this.#targetPage(params["targetId"] ?? this.#target).#info() };
      case "Target.setDiscoverTargets": {
        const discover = params["discover"] === true && includesTarget(params["filter"], "page");
        const start = discover && !browser.discover;
        browser.discover = discover;
        if (start)
          for (const page of this.#targets())
            this.#report({
              method: "Target.targetCreated",
              sessionId,
              params: { targetInfo: page.#info() },
            });
        return {};
      }
      case "Target.attachToBrowserTarget": {
        if (sessionId !== undefined) break;
        const id = randomUUID();
        this.#browsers.set(id, browserSession());
        this.#report({
          method: "Target.attachedToTarget",
          params: {
            sessionId: id,
            waitingForDebugger: false,
            targetInfo: {
              targetId: this.#browserId,
              type: "browser",
              title: "",
              url: "",
              attached: true,
              canAccessOpener: false,
            },
          },
        });
        return { sessionId: id };
      }
      case "Target.setAutoAttach": {
        browser.automatic =
          params["autoAttach"] === true && includesTarget(params["filter"], "page");
        if (browser.automatic) {
          await Promise.all(
            this.#targets().map((page) => this.#autoAttach(page, sessionId, browser)),
          );
        } else {
          await this.#detachPages(sessionId, true);
        }
        return {};
      }
      case "Target.attachToTarget":
        if (params["flatten"] !== true) break;
        return this.#targetPage(params["targetId"]).#attach(this, sessionId, browser, false);
      case "Target.detachFromTarget": {
        if (typeof child !== "string") break;
        const ending = this.#browsers.get(child);
        if (sessionId === undefined && ending) {
          ending.automatic = false;
          this.#browsers.delete(child);
          try {
            await this.#detachPages(child, false);
          } catch (error) {
            if (this.#browsers.get(undefined) === browser) this.#browsers.set(child, ending);
            throw error;
          }
          this.#report({ method: "Target.detachedFromTarget", params: { sessionId: child } });
          return {};
        }
        for (const target of this.#targets()) {
          const item = target.#sessions.get(child);
          if (item?.client === this && !item.child && item.parent === sessionId) {
            await target.#detach(child, item);
            return {};
          }
        }
        break;
      }
      case "Target.createTarget":
      case "Target.closeTarget":
      case "Target.activateTarget": {
        const daemon = client();
        if (!daemon || owner === undefined) break;
        if (method === "Target.createTarget") {
          const address = params["url"];
          if (typeof address !== "string") break;
          const opened = await daemon.call("preview.page.open", {
            sessionId: owner,
            target: { kind: "address", address },
          });
          const created = this.#targets().find((page) => page.#options.pageId === opened.pageId);
          if (!created) throw new Error("The new Preview page closed.");
          return { targetId: created.#target };
        }
        if (method === "Target.activateTarget") {
          const target = this.#targetPage(params["targetId"]);
          await daemon.call("preview.page.activate", {
            sessionId: owner,
            pageId: target.#options.pageId,
          });
          return {};
        }
        try {
          const target = this.#targetPage(params["targetId"]);
          await daemon.call("preview.page.close", {
            sessionId: owner,
            pageId: target.#options.pageId,
          });
          return { success: true };
        } catch {
          return { success: false };
        }
      }
      case "Browser.getVersion":
        return contents.debugger.sendCommand("Browser.getVersion");
      case "Browser.getWindowForTarget":
      case "Browser.getWindowBounds":
      case "Browser.setWindowBounds": {
        const target =
          method === "Browser.getWindowForTarget"
            ? this.#targetPage(params["targetId"] ?? this.#target)
            : this.#targets().find((page) => page.#options.contents.id === params["windowId"]);
        if (!target) break;
        if (method === "Browser.setWindowBounds") return {};
        const { x, y, width, height } = target.#options.bounds();
        const bounds = { left: x, top: y, width, height, windowState: "normal" };
        return method === "Browser.getWindowForTarget"
          ? { windowId: target.#options.contents.id, bounds }
          : { bounds };
      }
    }
    throw new Error("This command is outside the Preview browser.");
  }

  async #execute(
    command: Command,
    inputId: PreviewInputMessageId | undefined,
    viewport: boolean,
  ): Promise<unknown> {
    if (this.#target === undefined) throw new Error("This page is not attached.");
    if (command.method === "Emulation.setVisibleSize")
      throw new Error("Preview cannot change the native view size through the debugger.");
    const { sessionId } = command;
    const browser = this.#browsers.get(sessionId);
    if (browser) return this.#browserCommand(browser, command);
    if (sessionId !== undefined) {
      const own = this.#sessions.get(sessionId);
      if (own?.client === this && own.epoch === this.#epoch)
        return this.#pageCommand(own, sessionId, command, inputId, viewport);
      for (const page of this.#targets()) {
        const item = page.#sessions.get(sessionId);
        if (item?.client === this && item.epoch === this.#epoch)
          return page.#pageCommand(item, sessionId, command, inputId, viewport);
      }
    }
    throw new Error("This command is outside the Preview page.");
  }

  async #pageCommand(
    item: Attachment,
    sessionId: string,
    { method, params = {} }: Command,
    message: PreviewInputMessageId | undefined,
    viewport: boolean,
  ): Promise<unknown> {
    const { contents } = this.#options;
    const channel = contents.debugger;
    // Do not forward target queries, even when a native page would allow them.
    if (method === "Target.getTargetInfo") {
      const targetInfo = item.child ?? this.#info();
      if (params["targetId"] === undefined || params["targetId"] === targetInfo["targetId"])
        return { targetInfo };
    }
    if (method === "Target.detachFromTarget") {
      const child = params["sessionId"];
      if (typeof child === "string") {
        const attached = this.#sessions.get(child);
        if (attached?.child && attached.parent === sessionId && attached.client === item.client) {
          await this.#detach(child, attached);
          return {};
        }
      }
    }
    if (method === "Target.setAutoAttach") {
      if (params["autoAttach"] === false) await this.#resumeChildren(sessionId);
      return channel.sendCommand(
        method,
        {
          ...params,
          flatten: true,
          filter: [
            ...CHILD_TYPES.filter((type) => includesTarget(params["filter"], type)).map((type) => ({
              type,
            })),
            { exclude: true },
          ],
        },
        sessionId,
      );
    }
    if (method.startsWith("Target.") || method.startsWith("Browser."))
      throw new Error("This command is outside the Preview page.");
    if (method === "Runtime.runIfWaitingForDebugger") {
      if (!item.child) return {};
      const result = await channel.sendCommand(method, {}, sessionId);
      item.waiting = false;
      return result;
    }
    if (
      !item.child &&
      message === undefined &&
      (method === "Emulation.setFocusEmulationEnabled" ||
        method === "Page.setInterceptFileChooserDialog")
    ) {
      // A detach during release must not re-enable interception after the release.
      if (params["enabled"] === false) item.emulation.delete(method);
      const result = await channel.sendCommand(method, params, sessionId);
      if (params["enabled"] === true) item.emulation.add(method);
      return result;
    }
    if (method === "Emulation.setDeviceMetricsOverride") {
      const held = { asked: params, session: sessionId, scale: 1 };
      await this.#fit(held);
      if (this.#sessions.has(sessionId)) this.#setHeld(held);
      return {};
    }
    if (method === "Emulation.clearDeviceMetricsOverride") {
      await this.fill();
      return {};
    }
    if (
      method === "Network.emulateNetworkConditions" ||
      method === "Network.emulateNetworkConditionsByRule"
    ) {
      const response = await channel.sendCommand(method, params, sessionId);
      if (this.#sessions.has(sessionId)) {
        if (params["offline"] === true) this.#offline.add(sessionId);
        else this.#offline.delete(sessionId);
        this.#options.onConditions();
      }
      return response;
    }
    if (
      this.held &&
      (method === "Input.synthesizeScrollGesture" || method === "Input.synthesizePinchGesture")
    ) {
      throw new Error("This gesture is unavailable while Preview is fitted to a requested size.");
    }
    if (!item.child && method === "Page.startScreencast") {
      this.#options.prepareStream(Number(params["maxWidth"]), Number(params["maxHeight"]));
      item.stream = params;
      contents.setBackgroundThrottling(false);
    } else if (method === "Page.stopScreencast") {
      delete item.stream;
      if (![...this.#sessions.values()].some((session) => session.stream))
        contents.setBackgroundThrottling(true);
    }
    if (method === "Input.dispatchKeyEvent") delete params["nativeVirtualKeyCode"];
    const scale = viewport ? 1 : (this.#held?.scale ?? 1);
    const input = scale === 1 ? params : fittedInput(method, params, scale);
    if (message === undefined) return channel.sendCommand(method, input, sessionId);
    const epoch = this.#epoch;
    const prior = this.#relayed;
    this.#relayed = message;
    this.#inputCount++;
    const intercept = "Page.setInterceptFileChooserDialog";
    let pending;
    let failed = true;
    try {
      if (!item.child && !item.emulation.has(intercept)) {
        item.emulation.add(intercept);
        if (method !== intercept) {
          await channel.sendCommand(intercept, { enabled: true }, sessionId);
          if (this.#relayed !== message) throw new Error("Preview input changed.");
        }
      }
      pending = this.triggers.begin(method, input, message);
      const result = await channel.sendCommand(method, input, sessionId);
      failed = false;
      return result;
    } catch (error) {
      if (epoch === this.#epoch && this.#relayed === message) this.#relayed = prior;
      throw error;
    } finally {
      if (epoch === this.#epoch) this.#inputCount--;
      if (pending) await this.triggers.finish(pending, failed);
      else item.emulation.delete(intercept);
    }
  }

  /** A local press during dispatch belongs to neither party. */
  public localInput(): boolean {
    this.triggers.dismiss();
    const intercept = "Page.setInterceptFileChooserDialog";
    for (const [session, item] of this.#sessions) {
      if (item.emulation.delete(intercept)) {
        void this.#options.contents.debugger
          .sendCommand(intercept, { enabled: false }, session)
          .catch(() => this.#options.onFailure("Couldn’t release the Preview file chooser."));
      }
    }
    const notify = this.#relayed !== undefined && this.#relayed !== null;
    this.#relayed = this.#inputCount > 0 ? null : undefined;
    return notify;
  }

  /** Undefined means the system save dialog. Null means keep it without crediting a caller. */
  public get relayed(): PreviewInputMessageId | null | undefined {
    return this.#relayed;
  }

  public get transferSignal(): AbortSignal {
    return this.#transfers.signal;
  }

  public async fill(): Promise<void> {
    const held = this.#held;
    if (held !== undefined) {
      await this.#options.contents.debugger.sendCommand(
        "Emulation.clearDeviceMetricsOverride",
        {},
        held.session,
      );
      if (this.#held === held) this.#setHeld(undefined);
    }
  }

  public refit(): void {
    if (this.#held !== undefined)
      void this.#fit(this.#held).catch(() => {
        this.#options.onFailure("Couldn’t fit the requested page size.");
      });
  }

  /** Only the requested size reaches the pane. Scale and session ids stay in main. */
  public get conditions(): PreviewConditions {
    const asked = this.#held?.asked;
    return {
      offline: this.#offline.size > 0,
      ...(asked === undefined
        ? {}
        : { size: { width: Number(asked["width"]), height: Number(asked["height"]) } }),
    };
  }

  /** The capture shares the exact scale used to fit the agent's viewport and its input. */
  public get fitted(): { width: number; height: number; scale: number } | undefined {
    const { size } = this.conditions;
    if (!this.#held || !size || size.width <= 0 || size.height <= 0) return undefined;
    return { ...size, scale: this.#held.scale };
  }

  get held(): boolean {
    return this.#held !== undefined;
  }

  #setHeld(next: Emulation | undefined): void {
    const prior = this.held;
    this.#held = next;
    this.#options.onConditions();
    if (prior !== this.held) {
      const { pageId, client, onFailure } = this.#options;
      void client()
        ?.call("preview.page.size.report", { pageId, isHeld: this.held })
        .catch(() => {
          onFailure("Couldn’t report the Preview page size.");
        });
    }
  }

  async #fit(held: Emulation): Promise<void> {
    const { width, height } = this.#options.bounds();
    const askedWidth = Number(held.asked["width"]);
    const askedHeight = Number(held.asked["height"]);
    held.scale =
      width > 0 && height > 0 && askedWidth > 0 && askedHeight > 0
        ? Math.min(1, width / askedWidth, height / askedHeight)
        : 1;
    await this.#options.contents.debugger.sendCommand(
      "Emulation.setDeviceMetricsOverride",
      { ...held.asked, dontSetVisibleSize: true, scale: held.scale },
      held.session,
    );
  }

  #report(payload: Params): void {
    const { pageId, client, onFailure } = this.#options;
    if (!client()) return;
    const message = JSON.stringify(payload);
    const bytes = Buffer.byteLength(JSON.stringify({ pageId, message }));
    // Reserve room for the JSON-RPC envelope and bound the page's queued traffic.
    if (
      bytes > MAX_MESSAGE_BYTES - 1024 ||
      this.#outstanding + bytes > MAX_MESSAGE_BYTES * 2 ||
      this.#pending.length >= 512
    ) {
      if (
        payload["method"] === "Page.screencastFrame" &&
        typeof payload["sessionId"] === "string"
      ) {
        const token = (payload["params"] as Params)["sessionId"];
        void this.#options.contents.debugger
          .sendCommand("Page.screencastFrameAck", { sessionId: token }, payload["sessionId"])
          .catch(() => onFailure("Couldn’t release the Preview picture."));
      } else if (payload["id"] !== undefined && !payload["error"]) {
        this.#report({
          id: payload["id"],
          sessionId: payload["sessionId"],
          error: { code: -32000, message: "This Preview reply exceeds the message limit." },
        });
      } else onFailure("Preview could not deliver a debugger message within its byte limit.");
      return;
    }
    this.#outstanding += bytes;
    this.#pending.push({ message, bytes });
    if (!this.#sending) void this.#sendNext();
  }

  async #sendNext(): Promise<void> {
    const { pageId, client, onFailure } = this.#options;
    this.#sending = true;
    for (let entry = this.#pending.shift(); entry !== undefined; entry = this.#pending.shift()) {
      this.#outstanding -= entry.bytes;
      try {
        await client()?.call("preview.page.debugger.report", { pageId, message: entry.message });
      } catch {
        onFailure("The background service refused a Preview debugger message.");
      }
    }
    this.#sending = false;
  }
}
