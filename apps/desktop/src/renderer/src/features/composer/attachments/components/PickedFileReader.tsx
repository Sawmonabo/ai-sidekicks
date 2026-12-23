import { useCallback, useState } from "react";
import { decodeArtifactPayloadText } from "@ai-sidekicks/contracts/artifacts/payload-decoding";
import { FileReaderDialog } from "#renderer/components/FileReaderDialog/FileReaderDialog.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import {
  PicturePreview,
  type PictureCover,
} from "#renderer/components/PicturePreview/PicturePreview.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { readPick } from "../preview.js";
import type { ComposerStaging, PendingCopy } from "../staging.js";

/** Before a session exists, keep the pick in the first draft, including each covered revision. */
export function PickedFileReader({
  bridge,
  file,
  staging,
  close,
  restoreFocus,
  replace,
}: Props): React.JSX.Element {
  const clock = useClock();
  const read = useCallback((signal: AbortSignal) => readPick(bridge, file, signal), [bridge, file]);
  const { reply, retry } = useDaemonRead(read);
  const preview = reply?.status === "served" ? reply.value : undefined;
  const cover: PictureCover = (boxes, isOpen) =>
    staging.cover(async () => {
      if (!preview) throw new Error("Couldn't read the selected file");
      const result = await readPick(bridge, file, undefined, { digest: preview.digest, boxes });
      if (result.status === "refused") throw new Error(result.refusal.detail);
      const { bytes } = result.value;
      const ref = await bridge.native.savePastedImage(bytes.buffer, preview.ref);
      const next = staging.replacePick(file, ref, bytes.length);
      if (isOpen()) replace(next);
    });
  const picture = preview?.mimeType.startsWith("image/");
  const pdf = preview?.mimeType === "application/pdf";
  return (
    <FileReaderDialog name={file.name} close={close} restoreFocus={restoreFocus}>
      {reply?.status === "refused" ? (
        <InlineRefusal {...reply.refusal} onTryAgain={retry} />
      ) : preview === undefined ? (
        <LoadingNotice placement="block" title="Loading…" clock={clock} />
      ) : picture || preview.pageCount !== undefined ? (
        <PicturePreview
          key={file.clientStagingId}
          name={file.name}
          bytes={preview.bytes}
          naturalSize={preview.naturalSize}
          pageCount={preview.pageCount}
          cover={picture ? cover : undefined}
        />
      ) : pdf ? (
        <span>{file.name}</span>
      ) : (
        <PickedText bytes={preview.bytes} />
      )}
    </FileReaderDialog>
  );
}

interface Props {
  readonly bridge: PlatformBridge;
  readonly file: PendingCopy;
  readonly staging: ComposerStaging;
  readonly close: () => void;
  readonly restoreFocus: () => void;
  readonly replace: (file: PendingCopy) => void;
}

function PickedText({ bytes }: { readonly bytes: Uint8Array }): React.JSX.Element {
  const [content] = useState(() => decodeArtifactPayloadText(bytes));
  return (
    <pre className="meridian-composer-attachments__text">
      {content.status === "text" ? content.text : NO_PREVIEW_LINE}
    </pre>
  );
}
