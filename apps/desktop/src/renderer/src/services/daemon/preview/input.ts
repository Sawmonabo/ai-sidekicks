import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
import {
  PREVIEW_EDIT_REFUSED_CODE,
  type PreviewDeviceInput,
  type PreviewInputMessageId,
  type PreviewMenuEdit,
  type PreviewScreencastSubscribeRequest,
  type PreviewScreencastElement,
} from "@ai-sidekicks/contracts/preview/methods";
import type { PageInput, PageMenu, PageSurface } from "#renderer/components/RemotePage/source.js";
import { copyReadyContent } from "../../platform/clipboard/late-copy.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon } from "../reply.js";
import { pageFiles } from "./files.js";
import type { PageChooser } from "../../web/files/choose.js";

/** Queue only while the current page is connected. Old inputs never cross a reconnect. */
export function pageInput(
  bridge: PlatformBridge,
  page: Pick<PreviewScreencastSubscribeRequest, "pageId" | "sessionId">,
  surface: PageSurface,
  live: () => boolean,
  signal: AbortSignal,
  disconnect: () => void,
): PageInput & { receive(report: Exclude<PreviewScreencastElement, { kind: "frame" }>): void } {
  const files = pageFiles(bridge, page, surface, live, signal);
  const pending: PreviewDeviceInput[] = [];
  const confirmed = new Set<PreviewInputMessageId>();
  let sending = false;
  let early: PageMenu | PageChooser | undefined;
  let received: PageMenu | undefined;
  let displayed: PageMenu | undefined;
  let keyboardMenu = false;
  let mouseDown = false;
  let focusRevision = 0;
  const display = (): void => {
    if (received && !displayed && !keyboardMenu && !mouseDown && !sending && live()) {
      displayed = received;
      received = undefined;
      surface.menu(displayed);
    }
  };
  const deliver = (report: PageMenu | PageChooser): void => {
    if (report.kind === "fileChooser") files.choose(report);
    else {
      received = report;
      display();
    }
  };
  const window = surface.canvas.ownerDocument.defaultView!;
  const send: PageInput["send"] = (input) => {
    if (!live() || displayed) return;
    if (input.kind === "mouse" && input.type !== "move") mouseDown = input.type === "press";
    if (input.kind === "key" && (input.key === "F10" || input.key === "ContextMenu"))
      keyboardMenu = input.type === "down";
    if (
      (input.kind === "mouse" && input.type === "press") ||
      (input.kind === "touch" && input.type === "start") ||
      (input.kind === "key" && input.type === "down")
    ) {
      focusRevision++;
      surface.report(undefined);
    }
    if (received && input.kind === "mouse" && input.type === "move") return;
    const last = pending.at(-1);
    // A slow connection needs the latest position, not one stale point per pixel.
    if (
      (last?.kind === "mouse" &&
        input.kind === "mouse" &&
        input.type === "move" &&
        last.type === "move" &&
        input.button === last.button &&
        input.modifiers === last.modifiers) ||
      (last?.kind === "touch" &&
        input.kind === "touch" &&
        input.type === "move" &&
        last.type === "move")
    ) {
      pending[pending.length - 1] = input;
    } else if (
      last?.kind === "wheel" &&
      input.kind === "wheel" &&
      input.modifiers === last.modifiers
    ) {
      pending[pending.length - 1] = {
        ...input,
        deltaX: input.deltaX + last.deltaX,
        deltaY: input.deltaY + last.deltaY,
      };
    } else {
      if (pending.length >= MAX_PENDING_INPUTS) {
        disconnect();
        return;
      }
      pending.push(input);
    }
    if (!sending) void drain();
  };
  async function drain(): Promise<void> {
    sending = true;
    while (live()) {
      const input = pending.shift();
      if (!input) break;
      const reply = await callDaemon(bridge, "preview.screencast.input.send", { ...page, input });
      if (!live()) return;
      if (reply.status === "refused") {
        surface.report(reply.refusal.detail);
      } else {
        const { messageId } = reply.value;
        if (early?.messageId === messageId) deliver(early);
        else {
          confirmed.add(messageId);
          if (confirmed.size > MAX_PENDING_INPUTS)
            confirmed.delete(confirmed.values().next().value!);
        }
      }
      early = undefined;
    }
    sending = false;
    display();
  }
  async function edit(menu: PageMenu, edit: PreviewMenuEdit): Promise<void> {
    if (!live()) return;
    const reply = await callDaemon(bridge, "preview.screencast.edit", {
      ...page,
      messageId: menu.messageId,
      edit,
    });
    if (live() && reply.status === "refused")
      surface.report(
        reply.refusal.code === PREVIEW_EDIT_REFUSED_CODE
          ? "The page changed before that could run."
          : reply.refusal.detail,
      );
  }
  function paste(menu?: PageMenu): void {
    if (!live()) return;
    const failed = (): void => {
      if (live()) surface.report("Couldn't paste");
    };
    // The displayed window can differ from the preload document.
    if (!window.navigator.userActivation.isActive) {
      failed();
      return;
    }
    const revision = focusRevision;
    const copies = bridge.pendingClipboardCopies;
    const read = copies.isPending
      ? copies.settled().then((content) => {
          if (!content || typeof content === "string" || !("text" in content))
            throw new Error("No text to paste.");
          return content.text;
        })
      : bridge.native.readClipboardText();
    void read.then((text) => {
      if (!live() || !text) return;
      if (revision !== focusRevision) {
        surface.report("The page changed before that could run.");
        return;
      }
      if (menu) void edit(menu, { kind: "paste", text });
      else {
        send({ kind: "key", type: "down", key: "Unidentified", code: "", text, modifiers: 0 });
        send({ kind: "key", type: "up", key: "Unidentified", code: "", modifiers: 0 });
      }
    }, failed);
  }
  return {
    send,
    receive(report) {
      if (report.kind !== "menu" && report.kind !== "fileChooser") files.receive(report);
      else if (confirmed.delete(report.messageId)) deliver(report);
      else if (sending) early = report;
    },
    dismiss(menu) {
      if (menu === displayed) displayed = undefined;
    },
    copy(text, cut) {
      if (!live()) return;
      const failed = (): void => {
        if (live()) surface.report(COPY_OUTCOME_WORDS.failed);
      };
      void copyReadyContent(bridge, window, { text }, signal).then((written) => {
        if (!written) failed();
        else if (cut) void edit(cut, { kind: "cut" });
      }, failed);
    },
    paste,
    selectAll(menu) {
      void edit(menu, { kind: "selectAll" });
    },
  };
}

// Bound backlog and receipt history on the same connection, independent of frame rate.
const MAX_PENDING_INPUTS = 128;
