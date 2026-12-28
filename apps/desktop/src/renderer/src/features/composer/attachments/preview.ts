import type {
  SessionAttachmentPreviewChunk,
  SessionAttachmentPreviewCover,
} from "@ai-sidekicks/contracts/session/draft";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { withBytesPlaced } from "#shared/daemon/attachments.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { SESSION_ATTACHMENT_PREVIEW_STREAM } from "#shared/daemon/streams.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { stagingRefusalWords, type PendingCopy } from "./staging.js";
import type { BrowserPick } from "#renderer/services/web/files.js";

/** One page from the selected file, including its digest when the source supplies one. */
export type Preview = NativePreview | BrowserPick;

/** Read just this pick, abandoning its private spool as soon as the quick look closes. */
export async function readPick(
  bridge: PlatformBridge,
  file: PendingCopy,
  signal?: AbortSignal,
  cover?: SessionAttachmentPreviewCover,
  offset?: number,
): Promise<DaemonReply<Preview>> {
  const source = await file.source();
  if (source.status === "refused") {
    return {
      status: "refused",
      refusal: refuse("composer", "pick-failed", stagingRefusalWords(source.cause, undefined)),
    };
  }
  const failure = (detail: string): DaemonReply<Preview> => ({
    status: "refused",
    refusal: refuse("composer", "preview-failed", detail),
  });
  if (source.status === "resource") return failure("Resource still copying");
  const { ref } = source;
  if (signal?.aborted) return failure("Preview closed");
  if (typeof ref !== "string") {
    if (!bridge.files) return failure("Couldn't read the selected file");
    try {
      const value = await bridge.files.preview(ref, offset, signal);
      return { status: "served", value };
    } catch {
      return failure("Couldn't read the selected file");
    }
  }
  let release: (() => void) | undefined;
  try {
    return await new Promise<DaemonReply<Preview>>((resolve) => {
      let preview: NativePreview | undefined;
      let received = 0;
      const abort = (): void => resolve(failure("Preview closed"));
      const stop = bridge.daemon.subscribe(
        SESSION_ATTACHMENT_PREVIEW_STREAM,
        {
          path: ref,
          ...(cover === undefined ? {} : { cover }),
          ...(offset === undefined ? {} : { offset }),
        },
        (payload, attachments) => {
          const frame = withBytesPlaced(payload, attachments) as SessionAttachmentPreviewChunk;
          try {
            const length = frame.naturalSize !== undefined ? frame.sizeBytes : frame.bytes.length;
            preview ??= { ...frame, ref, bytes: new Uint8Array(length) };
            preview.bytes.set(frame.bytes, received);
            received += frame.bytes.length;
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
            received === preview.bytes.length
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

interface NativePreview extends Omit<SessionAttachmentPreviewChunk, "bytes"> {
  readonly ref: FilePathRef;
  readonly bytes: Uint8Array<ArrayBuffer>;
}
