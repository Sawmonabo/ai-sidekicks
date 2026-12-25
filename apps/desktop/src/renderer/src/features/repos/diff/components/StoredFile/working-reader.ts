// A working file can change during a scroll. Keep the selected checkout and version
// for every read. The page index also keeps each range's digest for a later visit.

import type {
  ProjectFileReadRequest,
  ProjectFileReadResponse,
} from "@ai-sidekicks/contracts/repo/git-reads";
import type { FilePathRef } from "#shared/preload-api.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { sameCheckout } from "#renderer/services/daemon/session/workspace.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { unreadableFileReason } from "../../model.js";
import { FilePages, type ReadBytes } from "./pages.js";

/** A working file whose next read needs a new index. */
export const FILE_CHANGED = "working-file-changed";
/** The service checked the entry and gave a specific reason it cannot be drawn. */
export const FILE_UNREADABLE = "working-file-unreadable";

/** A completed standalone read, including any editor action for this revision. */
export interface WorkingFile {
  readonly revision: string;
  readonly pages: FilePages | undefined;
  readonly fileRef: FilePathRef | undefined;
}

/** Read the current version once. A binary file still has its checked editor action. */
export async function readWorkingFile(
  bridge: PlatformBridge,
  address: Pick<ProjectFileReadRequest, "sessionId" | "path" | "checkout">,
  signal: AbortSignal,
): Promise<DaemonReply<WorkingFile>> {
  try {
    const first = await callDaemon(bridge, "project.file.read", address, { signal });
    if (first.status === "refused") return first;
    const opened = first.value;
    if (opened.outcome !== "window") throw readFailure(opened);
    const { checkout, revision, size } = opened;
    if (opened.offset !== 0 || (address.checkout && !sameCheckout(address.checkout, checkout))) {
      throw changedFile();
    }
    const read: ReadBytes = async (offset, length, rangeSignal, digest) => {
      const result = await callDaemon(
        bridge,
        "project.file.read",
        {
          ...address,
          checkout,
          window: { kind: "read", revision, offset, ...(digest !== undefined && { digest }) },
        },
        { signal: rangeSignal },
      );
      if (result.status === "refused") throw new RefusalError(result.refusal);
      const range = result.value;
      if (range.outcome !== "window") throw readFailure(range);
      if (
        !sameCheckout(range.checkout, checkout) ||
        range.revision !== revision ||
        range.offset !== offset ||
        range.size !== size ||
        range.bytes.length !== Math.min(length, size - offset) ||
        (digest !== undefined && digest !== range.digest)
      ) {
        throw changedFile();
      }
      return range;
    };
    const pages = await FilePages.open(opened, size, read, signal);
    if (pages && opened.verify) {
      for (const ranges of pages.verificationGroups()) {
        if (isReadAbandoned(signal)) throw new RefusalError(abandonedReadRefusal());
        const checked = await callDaemon(
          bridge,
          "project.file.read",
          { ...address, checkout, window: { kind: "verify", revision, ranges } },
          { signal },
        );
        if (checked.status === "refused") return checked;
        if (checked.value.outcome !== "verified") throw readFailure(checked.value);
      }
    }
    const fileRef = opened.openFile ? first.fileRefs?.[opened.openFile.path] : undefined;
    return { status: "served", value: { pages, fileRef, revision } };
  } catch (error) {
    return { status: "refused", refusal: coerceToRefusal(error, "review") };
  }
}

function readFailure(result: ProjectFileReadResponse): RefusalError {
  switch (result.outcome) {
    case "stale":
      return changedFile();
    case "unreadable":
      return new RefusalError(
        refuse("review", FILE_UNREADABLE, unreadableFileReason(result.reason)),
      );
    default:
      return new RefusalError(
        refuse("review", "file-range-missing", "No file range was returned."),
      );
  }
}

function changedFile(): RefusalError {
  return new RefusalError(refuse("review", FILE_CHANGED, "The file changed"));
}
