// One read for a drawn card and any concurrent copy of that same completed call. Only
// the files a reader opened stay in the feed once the last drawing or copy leaves.

import type {
  TranscriptPatchListRequest,
  TranscriptPatchListResponse,
} from "@ai-sidekicks/contracts/transcript/operations";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { READ_FAILED } from "#renderer/lib/reads/failure-codes.js";
import { isReadAbandoned, ReadScope } from "#renderer/lib/reads/scope.js";
import {
  OPEN_PATCH_FILES,
  type PatchLocation,
} from "#renderer/registries/inline-cards/registry.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { HeldValueKey, type HeldValues } from "#renderer/store/session/held-values.js";
import type { DiffModel } from "./model.js";

interface HeldPatch {
  readonly read: Promise<DaemonReply<DiffModel>>;
  readonly scope: ReadScope;
  readonly readers: Set<AbortSignal>;
}

const PATCHES = new HeldValueKey<ToolPatchReads>();
const CLOSED_FILES: ReadonlySet<number> = new Set();

/** The patch requests and disclosures of one feed. */
export class ToolPatchReads {
  readonly #active = new Map<string, HeldPatch>();
  readonly #opened: Map<string, ReadonlySet<number>>;

  private constructor(held: HeldValues | undefined) {
    this.#opened = held?.valueOf(OPEN_PATCH_FILES, () => new Map()) ?? new Map();
  }

  /** One holder inside the transcript, a private one for a standalone card. */
  public static of(held: HeldValues | undefined): ToolPatchReads {
    return held?.valueOf(PATCHES, () => new ToolPatchReads(held)) ?? new ToolPatchReads(undefined);
  }

  /** Only an explicit Show all lifts a file's cut. */
  public openFile(rowId: string, index: number): ReadonlySet<number> {
    const files = new Set(this.openFiles(rowId)).add(index);
    this.#opened.set(rowId, files);
    return files;
  }

  public openFiles(rowId: string): ReadonlySet<number> {
    return this.#opened.get(rowId) ?? CLOSED_FILES;
  }

  /** The last release drops the parsed patch and stops any remaining pages. */
  public read(
    bridge: PlatformBridge,
    location: PatchLocation,
    signal: AbortSignal,
    retained: DaemonReply<DiffModel> | undefined,
  ): Promise<DaemonReply<DiffModel>> {
    if (signal.aborted) {
      return Promise.resolve({ status: "refused", refusal: abandonedReadRefusal() });
    }
    const { rowId } = location;
    let held = this.#active.get(rowId);
    if (!held) {
      const scope = new ReadScope();
      const read =
        retained?.status === "served"
          ? Promise.resolve(retained)
          : readPatch(bridge, location, scope.openRound().signal);
      held = { read, scope, readers: new Set() };
      const active = held;
      this.#active.set(rowId, active);
      void read.then((answer) => {
        if (answer.status === "refused" && this.#active.get(rowId) === active) {
          this.#active.delete(rowId);
        }
      });
    }
    held.readers.add(signal);
    const release = (): void => {
      held.readers.delete(signal);
      if (held.readers.size) return;
      if (this.#active.get(rowId) === held) this.#active.delete(rowId);
      held.scope.abandon();
    };
    if (isReadAbandoned(signal)) release();
    else signal.addEventListener("abort", release, { once: true });
    return held.read;
  }
}

async function readPatch(
  bridge: PlatformBridge,
  { sessionId, toolCallId }: PatchLocation,
  signal: AbortSignal,
): Promise<DaemonReply<DiffModel>> {
  try {
    const pages: TranscriptPatchListResponse[] = [];
    let request: TranscriptPatchListRequest = { sessionId, toolCallId };
    for (;;) {
      const reply = await callDaemon(bridge, "transcript.patch.list", request, { signal });
      if (reply.status === "refused") return reply;
      pages.push(reply.value);
      if (!reply.value.next) break;
      request = { sessionId, toolCallId, cursor: reply.value.next };
    }
    const { diffModelFromPatchList } = await import("./read-model.js");
    if (isReadAbandoned(signal)) return { status: "refused", refusal: abandonedReadRefusal() };
    return {
      status: "served",
      value: diffModelFromPatchList(pages, { baseRef: "Before", headRef: "After" }),
    };
  } catch {
    // A parser error may quote a private path or a line of the change.
    return {
      status: "refused",
      refusal: refuse("patches", READ_FAILED, "The saved changes could not be read."),
    };
  }
}
