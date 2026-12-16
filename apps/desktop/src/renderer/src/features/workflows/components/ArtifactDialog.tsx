import "./ArtifactDialog.css";

import { Dialog } from "@base-ui/react/dialog";
import { useCallback, useEffect, useState } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { byteFigurePart } from "#renderer/lib/figure-sentence.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { readArtifactPage } from "#renderer/services/artifacts/payload-read.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { ActionButton } from "./ActionButton.js";

/** Read one stored version while the viewer is open. A PDF opens on its stored first page. */
export function ArtifactDialog(props: {
  readonly bridge: PlatformBridge;
  readonly artifactId: ArtifactId;
  readonly label: string;
  readonly onClose: () => void;
}): React.JSX.Element {
  const clock = useClock();
  const { bridge, artifactId } = props;
  const [{ page, version }, setPage] = useState<{ page: number; version: number | undefined }>({
    page: 0,
    version: undefined,
  });
  const load = useCallback(
    (signal: AbortSignal) =>
      readArtifactPage(
        (request) => callDaemon(bridge, "artifact.read", request, { signal }),
        artifactId,
        page,
        version,
      ),
    [bridge, artifactId, page, version],
  );
  const { reply: read, retry } = useDaemonRead(load);
  return (
    <Dialog.Root
      open
      onOpenChange={(open) => {
        if (!open) props.onClose();
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-dialog__backdrop"
        className="meridian-dialog meridian-workflow-artifact"
      >
        <div className="meridian-workflow-artifact__heading">
          <Dialog.Title className="meridian-dialog__title">{props.label}</Dialog.Title>
          <Dialog.Close className="meridian-clickable-word">Close</Dialog.Close>
        </div>
        {read === undefined ? (
          <LoadingNotice clock={clock} placement="block" title="Loading…" />
        ) : read.status === "refused" ? (
          <Nothing
            kind="error"
            placement="block"
            title={refusedActWords("open artifact", read.refusal)}
            action={<TryAgainButton onPress={retry} />}
            attempt={read.refusal}
          />
        ) : (
          <>
            <Dialog.Description className="meridian-dialog__description">
              <FigureSentence
                parts={[
                  byteFigurePart("wire", read.value.reply.manifest.size),
                  " · version ",
                  { wire: formatCount(read.value.reply.versionNumber) },
                ]}
              />
            </Dialog.Description>
            {read.value.body.kind === "picture" ? (
              <ImagePreview
                bytes={read.value.body.bytes}
                alt={
                  read.value.reply.pdfPreview === undefined
                    ? props.label
                    : `Page 1 of ${formatCount(read.value.reply.pdfPreview.pageCount)}`
                }
              />
            ) : (
              <>
                {read.value.body.isBinary ? <span>Binary file · bytes</span> : null}
                {page !== 0 || read.value.body.hasNext ? (
                  <div className="meridian-workflow-artifact__heading">
                    <ActionButton
                      disabled={page === 0}
                      onClick={() =>
                        setPage({ page: page - 1, version: read.value.reply.versionNumber })
                      }
                    >
                      Previous
                    </ActionButton>
                    Page {formatCount(page + 1)}
                    <ActionButton
                      disabled={!read.value.body.hasNext}
                      onClick={() =>
                        setPage({ page: page + 1, version: read.value.reply.versionNumber })
                      }
                    >
                      Next
                    </ActionButton>
                  </div>
                ) : null}
                <pre key={page} className="meridian-workflow-artifact__contents" tabIndex={0}>
                  {read.value.body.text}
                </pre>
              </>
            )}
          </>
        )}
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}

function ImagePreview({
  bytes,
  alt,
}: {
  readonly bytes: Uint8Array;
  readonly alt: string;
}): React.JSX.Element {
  const [address, setAddress] = useState<string>();
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    const next = URL.createObjectURL(new Blob([new Uint8Array(bytes)]));
    setAddress(next);
    return () => URL.revokeObjectURL(next);
  }, [bytes]);
  if (failed) return <Nothing kind="error" placement="block" title="Couldn't display picture" />;
  return (
    <img
      className="meridian-workflow-artifact__picture"
      alt={alt}
      src={address}
      onError={() => setFailed(true)}
    />
  );
}
