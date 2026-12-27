import { ARTIFACT_CHUNK_MAX_BYTES } from "@ai-sidekicks/contracts/artifacts/ingest";
import type { ArtifactPictureSize } from "@ai-sidekicks/contracts/artifacts/operations";
import type {
  ProjectFileRangeDigest,
  ReviewCheckout,
} from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { pictureCacheByteCap } from "#renderer/lib/picture-cache-cap.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { PictureRequest } from "#renderer/store/window/pane-open-requests.js";
import { abandonedReadRefusal, callDaemon, type DaemonReply } from "../reply.js";
import { unavailableFile } from "./open-changes.js";
import { workingFileWindows } from "./working-file.js";

/** The header reserves space. Inline display and quick look read the same revision. */
export interface ProjectPicture {
  readonly revision: string;
  readonly size: ArtifactPictureSize;
  readonly read: PictureRequest["read"];
}

/** Resolve only the local name under the checkout selected by this conversation. */
export async function readProjectPicture(
  bridge: PlatformBridge,
  sessionId: SessionId,
  file: { readonly candidate: string; readonly checkout: ReviewCheckout },
  signal: AbortSignal,
): Promise<DaemonReply<ProjectPicture | undefined>> {
  const address = { sessionId, path: file.candidate, checkout: file.checkout };
  const selected = await callDaemon(
    bridge,
    "project.file.read",
    { ...address, picture: true },
    { signal },
  );
  if (selected.status === "refused") return selected;
  const opened = selected.value;
  if (opened.outcome === "unreadable" && opened.reason === "permissionDenied")
    return { status: "refused", refusal: unavailableFile() };
  if (opened.outcome !== "picture" || !opened.naturalSize)
    return { status: "served", value: undefined };
  const size = opened.naturalSize;
  const read: PictureRequest["read"] = async (reader) => {
    try {
      if (
        opened.size + size.width * size.height * 4 >
        pictureCacheByteCap(bridge.app.physicalMemoryBytes)
      ) {
        throw new RefusalError(
          refuse("review", "git.readFailed", "This picture is too large to preview."),
        );
      }
      const windows = workingFileWindows(
        bridge,
        address,
        opened,
        () => new RefusalError(unavailableFile()),
      );
      const digests: ProjectFileRangeDigest[] = [];
      const bytes = new Uint8Array(opened.size);
      for (let offset = 0; offset < opened.size; offset += ARTIFACT_CHUNK_MAX_BYTES) {
        if (isReadAbandoned(reader)) throw new RefusalError(abandonedReadRefusal());
        const range = await windows.read(offset, ARTIFACT_CHUNK_MAX_BYTES, reader);
        bytes.set(range.bytes, offset);
        if (range.verify) digests.push({ offset, digest: range.digest });
      }
      if (digests.length > 0) await windows.verify(digests, reader);
      return { status: "served", value: { bytes } };
    } catch (error) {
      return { status: "refused", refusal: coerceToRefusal(error, "review") };
    }
  };
  return { status: "served", value: { revision: opened.revision, size, read } };
}
