import type {
  ContextMenuParams,
  Input,
  MouseInputEvent,
  WebContents,
  WebFrameMain,
} from "electron";
import type { PreviewInputMessageId, PreviewPoint } from "@ai-sidekicks/contracts/preview/methods";
import type {
  PreviewMenuTriggerSet,
  PreviewPageEditRequest,
  PreviewPageMenuReportRequest,
} from "@ai-sidekicks/contracts/preview/page-host";

type Params = Record<string, unknown>;
type Kind = "mouse" | "keyboard";
interface Mark {
  readonly kind: Kind;
  readonly id?: PreviewInputMessageId;
  button?: string;
  readonly point?: PreviewPoint;
  contested: boolean;
}

interface Held {
  readonly id: PreviewInputMessageId;
  readonly frame: WebFrameMain;
  readonly flags: ContextMenuParams["editFlags"];
  readonly canPaste: boolean;
  readonly button: string | undefined;
  readonly ready: Promise<boolean>;
}

interface Dispatch {
  readonly mouse: "mouseDown" | "mouseUp" | undefined;
  readonly button: string | undefined;
  readonly mark: Mark | undefined;
  claimed: boolean;
}

/** Correlate native events with debugger input until the renderer has answered. A
 * simultaneous local press always wins privacy, including in a process-isolated frame. */
export class MenuTriggers {
  readonly #marks = new Set<Mark>();
  readonly #pending = new Set<Dispatch>();
  #held: Held | undefined;
  readonly #contents: WebContents;
  readonly #set: PreviewMenuTriggerSet;

  public constructor(contents: WebContents, set: PreviewMenuTriggerSet) {
    this.#contents = contents;
    this.#set = set;
    contents.on("did-start-navigation", () => this.dismiss());
    contents.on("input-event", (_event, event) => {
      if (event.type === "touchStart") this.dismiss();
    });
  }

  public reset(): void {
    this.dismiss();
    this.#marks.clear();
    this.#pending.clear();
  }

  public dismiss(): void {
    this.#held = undefined;
  }

  public begin(method: string, input: Params, id: PreviewInputMessageId): Dispatch {
    const type = input["type"];
    const button = method === "Input.dispatchMouseEvent" ? String(input["button"]) : undefined;
    const mouse =
      button === undefined
        ? undefined
        : type === "mousePressed"
          ? "mouseDown"
          : type === "mouseReleased"
            ? "mouseUp"
            : undefined;
    const modifiers = Number(input["modifiers"] ?? 0);
    let mark: Mark | undefined;
    const completing =
      this.#held &&
      ((mouse === "mouseUp" && button === this.#held.button) ||
        (method === "Input.dispatchKeyEvent" &&
          type === "keyUp" &&
          input["key"] === this.#held.button));
    if (!completing) this.dismiss();
    if (mouse && this.#mouseTrigger(button, mouse, Boolean(modifiers & 2))) {
      const zoom = this.#contents.getZoomFactor();
      mark = this.#mark("mouse", id, {
        x: Number(input["x"]) * zoom,
        y: Number(input["y"]) * zoom,
      });
    } else if (
      method === "Input.dispatchKeyEvent" &&
      this.#keyTrigger(String(input["key"]), type === "keyUp", modifiers)
    ) {
      mark = this.#mark("keyboard", id);
    }
    const pending: Dispatch = {
      mouse,
      button: button ?? (typeof input["key"] === "string" ? input["key"] : undefined),
      mark,
      claimed: false,
    };
    if (mark && pending.button) mark.button = pending.button;
    this.#pending.add(pending);
    return pending;
  }

  public async finish(pending: Dispatch, failed: boolean): Promise<void> {
    if (!this.#pending.delete(pending)) return;
    const { mark } = pending;
    if (!mark) return;
    if (failed) {
      mark.contested = true;
      if (pending.claimed) this.#local(mark.kind);
      if (this.#held?.id === mark.id) this.dismiss();
    }
    await this.#expire(mark);
  }

  public mouse(input: MouseInputEvent): boolean {
    if (input.type !== "mouseDown" && input.type !== "mouseUp") return false;
    const trigger = this.#mouseTrigger(
      input.button,
      input.type,
      Boolean(input.modifiers?.includes("control") || input.modifiers?.includes("ctrl")),
    );
    for (const pending of this.#pending) {
      if (
        pending.claimed ||
        pending.mouse !== input.type ||
        pending.button !== input.button ||
        Boolean(pending.mark) !== trigger
      )
        continue;
      pending.claimed = true;
      return false;
    }
    if (trigger) this.#local("mouse");
    return trigger || input.type === "mouseDown";
  }

  public key(input: Input): boolean {
    const modifiers =
      Number(input.alt) +
      2 * Number(input.control) +
      4 * Number(input.meta) +
      8 * Number(input.shift);
    const trigger = this.#keyTrigger(input.key, input.type === "keyUp", modifiers);
    if (trigger) this.#local("keyboard");
    return trigger || input.type === "keyDown";
  }

  public menu(
    params: ContextMenuParams,
  ):
    | (PreviewPageMenuReportRequest["menu"] & { messageId: PreviewInputMessageId })
    | null
    | undefined {
    const { x, y, menuSourceType: kind, editFlags, frame } = params;
    if (kind !== "mouse" && kind !== "keyboard") return;
    const live = [...this.#marks].filter((mark) => mark.kind === kind);
    const mark = live.find((mark) => mark.id !== undefined && matches(mark.point, { x, y }));
    if (!mark?.id) {
      const local = live.find((mark) => mark.id === undefined);
      if (local) this.#marks.delete(local);
      return;
    }
    this.#marks.delete(mark);
    if (mark.contested) return null;
    const frameAddress = withoutCredentials(params.frameURL || params.pageURL);
    if (!frameAddress) return null;
    const password = params.formControlType === "input-password";
    const canCopy = editFlags.canCopy && !password;
    const linkUrl = withoutCredentials(params.linkURL);
    if (frame && frame === this.#contents.focusedFrame) {
      const ready = checkSelection(frame, true);
      this.#held = {
        id: mark.id,
        frame,
        ready,
        flags: editFlags,
        canPaste: params.isEditable,
        button: mark.button,
      };
    }
    return {
      messageId: mark.id,
      point: { x, y },
      frameAddress,
      isEditable: params.isEditable,
      ...(linkUrl ? { linkUrl } : {}),
      canCopy,
      canCut: canCopy && editFlags.canCut,
      canSelectAll: editFlags.canSelectAll,
      ...(canCopy && params.selectionText ? { selectionText: params.selectionText } : {}),
    };
  }

  public async edit({ messageId, edit }: PreviewPageEditRequest): Promise<void> {
    const held = this.#held;
    const stale = (): never => {
      throw new Error("That menu has closed.");
    };
    if (
      !held ||
      held.id !== messageId ||
      !(await held.ready) ||
      this.#held !== held ||
      this.#contents.focusedFrame !== held.frame ||
      !(await checkSelection(held.frame, false)) ||
      this.#held !== held ||
      this.#contents.focusedFrame !== held.frame
    )
      return stale();
    this.dismiss();
    switch (edit.kind) {
      case "paste":
        if (!held.canPaste) return stale();
        await this.#contents.insertText(edit.text);
        break;
      case "selectAll":
        if (!held.flags.canSelectAll) return stale();
        this.#contents.selectAll();
        break;
      case "cut":
        if (!held.flags.canCut) return stale();
        this.#contents.delete();
        break;
    }
  }

  #mouseTrigger(
    button: string | undefined,
    type: "mouseDown" | "mouseUp",
    control: boolean,
  ): boolean {
    if (button === "right") return (type === "mouseDown") === (this.#set.rightButton === "press");
    return this.#set.hasControlLeftPress && button === "left" && control && type === "mouseDown";
  }

  #keyTrigger(key: string, up: boolean, modifiers: number): boolean {
    if (key === "ContextMenu" && modifiers === 0)
      return up === (this.#set.contextMenuKey === "release");
    return this.#set.hasShiftF10Press && key === "F10" && !up && modifiers === 8;
  }

  #local(kind: Kind): void {
    void this.#expire(this.#mark(kind));
  }

  #mark(kind: Kind, id?: PreviewInputMessageId, point?: PreviewPoint): Mark {
    const mark: Mark = {
      kind,
      ...(id ? { id } : {}),
      ...(point ? { point } : {}),
      contested: false,
    };
    for (const other of this.#marks) {
      if (other.kind !== kind || !matches(other.point, point)) continue;
      if (other.id) other.contested = true;
      if (id) mark.contested = true;
    }
    this.#marks.add(mark);
    return mark;
  }

  async #expire(mark: Mark): Promise<void> {
    if (!this.#marks.has(mark)) return;
    try {
      if (!this.#contents.isDestroyed())
        await Promise.allSettled(
          this.#contents.mainFrame.framesInSubtree.map((frame) =>
            frame.executeJavaScript("void 0"),
          ),
        );
    } catch {
      this.dismiss();
    } finally {
      this.#marks.delete(mark);
    }
  }
}

/** Scale injected browser-tool coordinates into the held native view once. */
export function fittedInput(method: string, params: Params, scale: number): Params {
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

function matches(a?: PreviewPoint, b?: PreviewPoint): boolean {
  return !a || !b || (Math.abs(a.x - b.x) <= 1 && Math.abs(a.y - b.y) <= 1);
}

function withoutCredentials(text: string): string | undefined {
  const url = URL.parse(text);
  if (!url) return;
  url.username = "";
  url.password = "";
  return url.href;
}

// Keep references in the frame. A page can only influence edits in its own focused frame.
async function checkSelection(frame: WebFrameMain, capture: boolean): Promise<boolean> {
  try {
    const answer: unknown = await frame.executeJavaScript(`(() => {
      const key=Symbol.for("preview.menu.selection");
      const focus=document.activeElement, range=getSelection();
      const state=[focus,focus?.selectionStart,focus?.selectionEnd,range?.anchorNode,
          range?.anchorOffset,range?.focusNode,range?.focusOffset];
      if(${capture}) {globalThis[key]=state; return true;}
      const same=state.every((value,index)=>value===globalThis[key]?.[index]);
      delete globalThis[key];
      return same;
    })()`);
    return answer === true;
  } catch {
    return false;
  }
}
