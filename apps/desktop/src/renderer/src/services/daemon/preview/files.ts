import {
  PREVIEW_FILE_PART_MAX_BYTES,
  type PreviewScreencastElement,
  type PreviewScreencastSaveAcknowledgeRequest,
  type PreviewScreencastSubscribeRequest,
} from "@ai-sidekicks/contracts/preview/methods";
import type { PageSurface } from "#renderer/components/RemotePage/source.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon } from "../reply.js";
import type { PageChooser } from "../../web/files/choose.js";

/** Keep transfers on the same page and connection as the picture, even while a picker is open. */
export function pageFiles(
  bridge: PlatformBridge,
  page: Pick<PreviewScreencastSubscribeRequest, "pageId" | "sessionId">,
  surface: PageSurface,
  live: () => boolean,
  signal: AbortSignal,
): {
  choose(chooser: PageChooser): void;
  receive(message: SaveMessage): void;
} {
  let active: Save | undefined;
  let requested: PromiseWithResolvers<Part> | undefined;
  let asking: PageChooser | undefined;
  let settled: Save["saveId"] | undefined;
  const interrupted = new Error("The download was interrupted.");
  const clear = (): void => {
    requested?.reject(interrupted);
    requested = undefined;
    active = undefined;
    asking = undefined;
    surface.hold(undefined);
    surface.choose(undefined);
  };
  signal.addEventListener("abort", clear, { once: true });
  async function answer(chooser: PageChooser, pick: boolean): Promise<void> {
    if (!live() || asking !== chooser) return;
    const { messageId } = chooser;
    const files = bridge.files;
    surface.choose(undefined);
    const result =
      pick && files
        ? await files.chooseForPage(
            {
              bridge,
              canPickFolder: bridge.web?.canPickFolder !== false,
              document: surface.canvas.ownerDocument,
              ...(page.sessionId ? { sessionId: page.sessionId } : {}),
            },
            chooser,
            signal,
          )
        : {
            choice: { ...page, messageId, files: [] },
            notice: pick ? "Couldn’t choose files." : undefined,
          };
    if (!live() || asking !== chooser) return;
    if ("needsPress" in result) {
      ask(chooser);
      return;
    }
    asking = undefined;
    const reply = await callDaemon(bridge, "preview.screencast.file.choose", result.choice);
    if (!live()) return;
    if (result.notice) surface.report(result.notice);
    else if (reply.status === "refused") surface.report(reply.refusal.detail);
  }
  function ask(chooser: PageChooser): void {
    let waiting = true;
    surface.choose({
      mode: chooser.mode,
      respond(pick) {
        if (!waiting) return;
        waiting = false;
        void answer(chooser, pick);
      },
    });
  }
  function browserParts(
    save: Save,
    target: PreviewScreencastSaveAcknowledgeRequest,
  ): ReadableStream<Uint8Array> {
    let offset = 0;
    return new ReadableStream<Uint8Array>(
      {
        async pull(controller) {
          if (!live() || active !== save) throw interrupted;
          if (offset === save.size) {
            controller.close();
            return;
          }
          // A part may arrive before its call's receipt. Give the disk writer neither
          // until both agree, and release no further credit until it asks again.
          const next = Promise.withResolvers<Part>();
          requested = next;
          try {
            const [, part] = await Promise.all([
              callDaemon(bridge, "preview.screencast.save.read", { ...target, offset }).then(
                (reply) => {
                  if (reply.status === "refused") throw interrupted;
                },
              ),
              next.promise,
            ]);
            if (
              !live() ||
              active !== save ||
              part.part.length === 0 ||
              part.part.length > PREVIEW_FILE_PART_MAX_BYTES ||
              part.part.length > save.size - offset
            )
              throw interrupted;
            offset += part.part.length;
            if (part.isLastPart !== (save.size === offset)) throw interrupted;
            controller.enqueue(part.part);
            if (part.isLastPart) controller.close();
          } finally {
            if (requested === next) requested = undefined;
          }
        },
      },
      { highWaterMark: 0 },
    );
  }
  async function settle(save: Save, keep: boolean): Promise<void> {
    if (!live() || active !== save) return;
    surface.hold(undefined);
    const { fileName, folderPath, size, saveId } = save;
    const target = { ...page, saveId };
    if (keep) {
      try {
        if (!bridge.native.saveFile) throw interrupted;
        await bridge.native.saveFile(
          {
            ...target,
            fileName,
            size,
            ...(folderPath !== undefined ? { folderPath } : {}),
            ...(bridge.web ? { parts: browserParts(save, target) } : {}),
          },
          signal,
        );
      } catch {
        if (live() && active === save) surface.report(`Couldn’t save ${fileName}.`, true);
        return;
      }
    }
    if (!live() || active !== save) return;
    // Settling can release the next save onto this subscription before the call returns.
    settled = saveId;
    active = undefined;
    const reply = await callDaemon(bridge, "preview.screencast.save.acknowledge", target);
    if (live() && reply.status === "refused") surface.report(reply.refusal.detail, true);
  }
  return {
    choose(chooser) {
      if (!live() || asking) return;
      asking = chooser;
      if (surface.canvas.ownerDocument.defaultView?.navigator.userActivation?.isActive === false)
        ask(chooser);
      else void answer(chooser, true);
    },
    receive(message) {
      if (!live()) return;
      switch (message.kind) {
        case "saveCanceled":
          surface.report(
            `${message.fileName} wasn't saved: ${message.onThisComputer ? "this computer" : surface.machine()} is low on disk space`,
          );
          return;
        case "savePart":
          if (active?.saveId === message.saveId) requested?.resolve(message);
          return;
        case "save": {
          if (active || message.saveId === settled) return;
          active = message;
          if (!message.isHeld) {
            void settle(message, true);
            return;
          }
          let waiting = true;
          surface.hold({
            name: message.fileName,
            respond(keep) {
              if (!waiting) return;
              waiting = false;
              void settle(message, keep);
            },
          });
        }
      }
    },
  };
}
type SaveMessage = Extract<
  PreviewScreencastElement,
  { kind: "save" | "savePart" | "saveCanceled" }
>;
type Save = Extract<SaveMessage, { kind: "save" }>;
type Part = Extract<SaveMessage, { kind: "savePart" }>;
