import type { Rectangle, WebContents } from "electron";
import { MAX_MESSAGE_BYTES } from "@ai-sidekicks/contracts/jsonrpc/framing";
import type { PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type { PreviewDebuggerTargetId } from "@ai-sidekicks/contracts/preview/page-host";
import type { PreviewConditions } from "#shared/preview.js";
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

interface DebuggerOptions {
  readonly contents: WebContents;
  readonly pageId: PreviewPageId;
  readonly client: () => MainDaemonClient | undefined;
  readonly bounds: () => Rectangle;
  readonly onConditions: () => void;
  readonly onInput: (id: number) => void;
  readonly onFailure: (message: string) => void;
}

/** One in-process debugger, attached only to its isolated page. Every session must have been
 * created here against this same target before it may carry a command. */
export class PageDebugger {
  readonly #options: DebuggerOptions;
  readonly #sessions = new Set<string>();
  #target: PreviewDebuggerTargetId | undefined;
  #held: Emulation | undefined;
  readonly #offline = new Set<string>();
  #outstanding = 0;
  readonly #pending: { message: string; bytes: number }[] = [];
  #sending = false;
  #epoch = 0;

  public constructor(options: DebuggerOptions) {
    this.#options = options;
    const channel = options.contents.debugger;
    channel.on("message", (_event, method, params: Params, sessionId) => {
      if (method === "Target.detachedFromTarget") {
        const detached = String(params["sessionId"]);
        this.#sessions.delete(detached);
        if (this.#offline.delete(detached)) this.#options.onConditions();
        if (this.#held?.session === detached) this.#setHeld(undefined);
      }
      if (method === "Target.attachedToTarget") {
        const info = params["targetInfo"] as { targetId: string; type: string };
        if (
          info.targetId !== this.#target &&
          (!sessionId || !this.#sessions.has(sessionId) || info.type !== "iframe")
        )
          return;
        this.#sessions.add(String(params["sessionId"]));
      } else if (method.startsWith("Target.") && method !== "Target.detachedFromTarget") return;
      this.#report({ method, params, ...(sessionId ? { sessionId } : {}) });
    });
    channel.on("detach", () => {
      this.#target = undefined;
      this.#sessions.clear();
      this.#offline.clear();
      this.#setHeld(undefined);
    });
  }

  public async attach(): Promise<PreviewDebuggerTargetId> {
    const channel = this.#options.contents.debugger;
    if (this.#target !== undefined && channel.isAttached()) return this.#target;
    if (!channel.isAttached()) channel.attach();
    const { targetInfo } = (await channel.sendCommand("Target.getTargetInfo")) as {
      targetInfo: { targetId: PreviewDebuggerTargetId };
    };
    this.#target = targetInfo.targetId;
    return this.#target;
  }

  public disconnect(): void {
    this.#epoch++;
    this.#pending.length = 0;
    this.#outstanding = 0;
    const { contents } = this.#options;
    if (!contents.isDestroyed() && contents.debugger.isAttached()) contents.debugger.detach();
  }

  public dispatch(message: string): void {
    const command = JSON.parse(message) as Command;
    const { id, sessionId } = command;
    const reply = sessionId === undefined ? { id } : { id, sessionId };
    const epoch = this.#epoch;
    void this.#execute(command).then(
      (result: unknown) => {
        if (this.#epoch === epoch) this.#report({ ...reply, result: result ?? {} });
      },
      (error: unknown) => {
        if (this.#epoch === epoch)
          this.#report({ ...reply, error: { code: -32000, message: describeFailure(error) } });
      },
    );
  }

  async #execute({ id, method, params = {}, sessionId }: Command): Promise<unknown> {
    const { contents } = this.#options;
    const channel = contents.debugger;
    if (this.#target === undefined) throw new Error("This page is not attached.");
    if (
      method === "Target.attachToTarget" &&
      sessionId === undefined &&
      params["targetId"] === this.#target &&
      params["flatten"] === true
    ) {
      const result = (await channel.sendCommand(method, {
        targetId: this.#target,
        flatten: true,
      })) as { sessionId: string };
      this.#sessions.add(result.sessionId);
      return result;
    }
    if (
      method === "Target.detachFromTarget" &&
      sessionId === undefined &&
      this.#sessions.has(String(params["sessionId"]))
    ) {
      return channel.sendCommand(method, { sessionId: params["sessionId"] });
    }
    if (
      sessionId === undefined ||
      !this.#sessions.has(sessionId) ||
      method.startsWith("Browser.") ||
      (method.startsWith("Target.") && method !== "Target.setAutoAttach")
    )
      throw new Error("This command is outside the Preview page.");
    if (method === "Target.setAutoAttach") {
      return channel.sendCommand(
        method,
        { ...params, flatten: true, filter: [{ type: "iframe" }, { exclude: true }] },
        sessionId,
      );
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
    if (method.startsWith("Input.")) this.#options.onInput(id);
    const scale = this.#held?.scale ?? 1;
    return channel.sendCommand(
      method,
      scale === 1 ? params : fittedInput(method, params, scale),
      sessionId,
    );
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
      if (payload["id"] !== undefined && !payload["error"]) {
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

function fittedInput(method: string, params: Params, scale: number): Params {
  const point = (source: Params, round = false): Params => {
    const scaled = (value: unknown): number =>
      round ? Math.round(Number(value) * scale) : Number(value) * scale;
    return { ...source, x: scaled(source["x"]), y: scaled(source["y"]) };
  };
  switch (method) {
    case "Input.dispatchMouseEvent":
    case "Input.synthesizeTapGesture":
      return point(params);
    case "Input.emulateTouchFromMouseEvent":
      return point(params, true);
    case "Input.dispatchTouchEvent":
      return {
        ...params,
        touchPoints: (params["touchPoints"] as Params[]).map((touch) => ({
          ...point(touch),
          radiusX: Number(touch["radiusX"] ?? 1) * scale,
          radiusY: Number(touch["radiusY"] ?? 1) * scale,
        })),
      };
    default:
      return params;
  }
}
