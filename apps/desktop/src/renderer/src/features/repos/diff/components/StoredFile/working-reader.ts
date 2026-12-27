// A working file can change during a scroll. Keep the selected checkout and version
// for every read. The page index also keeps each range's digest for a later visit.

import type {
  ProjectFileReadRequest,
  ProjectFileReadResponse,
} from "@ai-sidekicks/contracts/repo/git-reads";
import type { FilePathRef } from "#shared/preload-api.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import { workingFileWindows } from "#renderer/services/daemon/session/working-file.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { unreadableFileReason } from "../../model.js";
import { FilePages } from "./pages.js";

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
    const { revision, size } = opened;
    if (opened.offset !== 0) throw changedFile();
    const windows = workingFileWindows(bridge, address, opened, readFailure);
    const pages = await FilePages.open(opened, size, windows.read, signal);
    if (pages && opened.verify) await windows.verify(pages.digests(), signal);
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
