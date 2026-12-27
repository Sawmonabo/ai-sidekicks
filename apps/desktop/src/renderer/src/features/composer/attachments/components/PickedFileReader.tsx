import { useCallback } from "react";
import { FileReaderDialog } from "#renderer/components/FileReaderDialog/FileReaderDialog.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import {
  PicturePreview,
  type PictureCover,
} from "#renderer/components/PicturePreview/PicturePreview.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PickedFilePane } from "./PickedFilePane.js";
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
      if (!preview?.digest) throw new Error("Couldn't read the selected file");
      if (typeof preview.ref !== "string") {
        if (!bridge.files) throw new Error("Couldn't cover picture");
        const covered = await bridge.files.cover(preview.ref, preview.digest, boxes);
        const next = staging.replacePick(file, covered, covered.size);
        if (isOpen()) replace(next);
        return;
      }
      const result = await readPick(bridge, file, undefined, { digest: preview.digest, boxes });
      if (result.status === "refused") throw new Error(result.refusal.detail);
      if (!bridge.native.savePastedImage || typeof result.value.ref !== "string")
        throw new Error("Couldn't cover picture");
      const { bytes } = result.value;
      const ref = await bridge.native.savePastedImage(bytes.buffer, preview.ref);
      const next = staging.replacePick(file, ref, bytes.length);
      if (isOpen()) replace(next);
    });
  const pdf = preview?.mimeType === "application/pdf";
  if (preview && !pdf && !preview.mimeType.startsWith("image/")) {
    return (
      <PickedFilePane
        bridge={bridge}
        file={file}
        close={close}
        restoreFocus={restoreFocus}
        first={preview}
      />
    );
  }
  return (
    <FileReaderDialog name={file.name} close={close} restoreFocus={restoreFocus}>
      {reply?.status === "refused" ? (
        <InlineRefusal {...reply.refusal} isQuiet onTryAgain={retry} />
      ) : preview === undefined ? (
        <LoadingNotice placement="block" title="Loading…" clock={clock} />
      ) : preview.naturalSize !== undefined ? (
        <PicturePreview
          key={file.clientStagingId}
          name={file.name}
          bytes={typeof preview.ref === "string" ? preview.bytes : preview.ref}
          naturalSize={preview.naturalSize}
          pageCount={preview.pageCount}
          cover={pdf || !preview.digest ? undefined : cover}
        />
      ) : (
        <span>{file.name}</span>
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
