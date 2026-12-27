// Only the console can accept a held save. Ask the helper for the file's name and
// size, and keep its identity pinned through the system dialog and final rename.
import { validateMachineConnectionSubscribeRequest } from "@ai-sidekicks/contracts/machine/connection";
import {
  PREVIEW_FILE_PART_MAX_BYTES,
  PREVIEW_PAGE_ID_MAX_LEN,
  PREVIEW_SAVE_ID_MAX_LEN,
} from "@ai-sidekicks/contracts/preview/methods";
import { validateSessionId } from "@ai-sidekicks/contracts/session/id";
import type { IpcMainInvokeEvent, SaveDialogReturnValue } from "electron";
import * as z from "zod/mini";

import type { DesktopPageSave } from "#shared/preload-api.js";
import type { PageSaveOffer, PageSaveRead } from "#main/services/daemon/client/messages.js";
import type { ClientHelperProcess } from "#main/services/daemon/client/process.js";
import {
  writeOwnerOnlyFile,
  type OwnerOnlyFileOperatingSystem,
} from "#main/services/owner-only-file.js";

const selection = z.strictObject({
  requestId: z.uuid(),
  selection: z.custom<DesktopPageSave["selection"]>(validateMachineConnectionSubscribeRequest),
  pageId: z.string().check(z.minLength(1), z.maxLength(PREVIEW_PAGE_ID_MAX_LEN)),
  sessionId: z.optional(z.custom(validateSessionId)),
  saveId: z.string().check(z.minLength(1), z.maxLength(PREVIEW_SAVE_ID_MAX_LEN)),
});

/** One native dialog and one part in flight across the console's page views. */
export class PageSaves {
  readonly #pending = new Map<string, AbortController>();
  readonly #helper: Pick<ClientHelperProcess, "readPageSave">;
  readonly #system: OwnerOnlyFileOperatingSystem;
  readonly #dialog: (name: string) => Promise<SaveDialogReturnValue>;
  #idle: Promise<void> = Promise.resolve();

  public constructor(
    helper: Pick<ClientHelperProcess, "readPageSave">,
    system: OwnerOnlyFileOperatingSystem,
    dialog: (name: string) => Promise<SaveDialogReturnValue>,
  ) {
    this.#helper = helper;
    this.#system = system;
    this.#dialog = dialog;
  }

  public cancel(requestId: unknown): void {
    this.#pending.get(z.uuid().parse(requestId))?.abort();
  }

  public async save(event: IpcMainInvokeEvent, request: unknown): Promise<void> {
    const source = selection.parse(request) as DesktopPageSave;
    const id = source.requestId;
    if (this.#pending.has(id)) throw new Error("This page save is already open.");
    const stop = new AbortController();
    const { signal } = stop;
    const cancel = (): void => stop.abort();
    const { sender, senderFrame } = event;
    const read: PageSaveRead = { windowId: sender.id, source };
    const check = (): void => {
      signal.throwIfAborted();
      if (sender.isDestroyed() || sender.mainFrame !== senderFrame)
        throw new Error("The page is no longer connected.");
    };
    this.#pending.set(id, stop);
    sender.once("destroyed", cancel);
    try {
      const first = await this.#helper.readPageSave(read, signal);
      if (!("offerId" in first) || !Number.isSafeInteger(first.size) || first.size < 0)
        throw new Error("This page save is incomplete.");
      const held = { ...read, offerId: first.offerId };
      const confirm = async (): Promise<void> => {
        check();
        const current = await this.#helper.readPageSave(held, signal);
        if (!("offerId" in current) || current.offerId !== first.offerId)
          throw new Error("The page save changed.");
        check();
      };
      const writing = this.#idle.then(async () => {
        await confirm();
        const chosen = await this.#dialog(first.fileName);
        check();
        if (chosen.canceled) return;
        await writeOwnerOnlyFile(
          chosen.filePath,
          this.#parts(held, first, signal),
          this.#system,
          confirm,
        );
      });
      this.#idle = writing.catch(() => undefined);
      await writing;
    } finally {
      this.#pending.delete(id);
      sender.removeListener("destroyed", cancel);
    }
  }

  async *#parts(
    held: PageSaveRead,
    offer: PageSaveOffer,
    signal: AbortSignal,
  ): AsyncGenerator<Uint8Array> {
    let offset = 0;
    do {
      const reply = await this.#helper.readPageSave({ ...held, offset }, signal);
      signal.throwIfAborted();
      if (
        !("part" in reply) ||
        !(reply.part instanceof Uint8Array) ||
        reply.part.byteLength > PREVIEW_FILE_PART_MAX_BYTES ||
        reply.part.byteLength > offer.size - offset ||
        (reply.part.byteLength === 0 && offer.size !== 0)
      )
        throw new Error("The page save is incomplete.");
      offset += reply.part.byteLength;
      if (reply.isLastPart !== (offset === offer.size))
        throw new Error("The page save has the wrong size.");
      yield reply.part;
    } while (offset < offer.size);
  }
}
