import type {
  SessionAttachmentPreviewChunk,
  SessionAttachmentPreviewCover,
} from "@ai-sidekicks/contracts/session/draft";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { withBytesPlaced } from "#renderer/services/daemon/wire/attachments.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { SESSION_ATTACHMENT_PREVIEW_STREAM } from "#shared/daemon/streams.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { stagingRefusalWords, type PendingCopy } from "./staging.js";

/** Read just this pick, abandoning its private spool as soon as the quick look closes. */
export async function readPick(
  bridge: PlatformBridge,
  file: PendingCopy,
  signal?: AbortSignal,
  cover?: SessionAttachmentPreviewCover,
): Promise<DaemonReply<Preview>> {
  const source = await file.source();
  if (source.status === "refused") {
    return {
      status: "refused",
      refusal: refuse("composer", "pick-failed", stagingRefusalWords(source.cause, undefined)),
    };
  }
  const { ref } = source;
  const failure = (detail: string): DaemonReply<Preview> => ({
    status: "refused",
    refusal: refuse("composer", "preview-failed", detail),
  });
  if (signal?.aborted) return failure("Preview closed");
  let release: (() => void) | undefined;
  try {
    return await new Promise<DaemonReply<Preview>>((resolve) => {
      let preview: Preview | undefined;
      let offset = 0;
      const abort = (): void => resolve(failure("Preview closed"));
      const stop = bridge.daemon.subscribe(
        SESSION_ATTACHMENT_PREVIEW_STREAM,
        { path: ref, ...(cover === undefined ? {} : { cover }) },
        (payload, attachments) => {
          const frame = withBytesPlaced(payload, attachments) as SessionAttachmentPreviewChunk;
          try {
            preview ??= { ...frame, ref, bytes: new Uint8Array(frame.sizeBytes) };
            preview.bytes.set(frame.bytes, offset);
            offset += frame.bytes.length;
          } catch (error) {
            resolve({
              status: "refused",
              refusal: coerceToRefusal(error, "composer", "preview-failed"),
            });
          }
        },
        (end) => {
          if (
            end.reason === "completed" &&
            preview !== undefined &&
            offset === preview.bytes.length
          ) {
            resolve({ status: "served", value: preview });
          } else {
            resolve(
              failure(
                end.reason === "refused" ? end.refusal.message : "Couldn't read the selected file",
              ),
            );
          }
        },
      );
      signal?.addEventListener("abort", abort, { once: true });
      release = () => {
        signal?.removeEventListener("abort", abort);
        stop();
      };
    });
  } catch (error) {
    return { status: "refused", refusal: coerceToRefusal(error, "composer", "preview-failed") };
  } finally {
    release?.();
  }
}

interface Preview extends Omit<SessionAttachmentPreviewChunk, "bytes"> {
  readonly ref: FilePathRef;
  readonly bytes: Uint8Array<ArrayBuffer>;
}
