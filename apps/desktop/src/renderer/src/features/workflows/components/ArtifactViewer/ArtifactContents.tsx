import "./ArtifactContents.css";

import { useCallback, useState } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { SaveArtifact } from "#renderer/components/SaveArtifact/SaveArtifact.js";
import { ArtifactPicture } from "#renderer/components/ArtifactPicture/ArtifactPicture.js";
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
import { ActionButton } from "../ActionButton.js";

/** Read one stored version while the viewer is open. A PDF opens on its stored first page. */
export function ArtifactContents(props: {
  readonly bridge: PlatformBridge;
  readonly artifactId: ArtifactId;
  readonly label: string;
  readonly active: boolean;
}): React.JSX.Element | null {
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
  const { reply: read, retry } = useDaemonRead(props.active ? load : undefined);
  if (!props.active) return null;
  if (read === undefined) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (read.status === "refused") {
    return (
      <Nothing
        kind="error"
        placement="block"
        title={refusedActWords("open artifact", read.refusal)}
        action={retry && <TryAgainButton onPress={retry} />}
        attempt={read.refusal}
      />
    );
  }
  const { body, reply } = read.value;
  const turnPage = (next: number): void => setPage({ page: next, version: reply.versionNumber });
  return (
    <>
      <p className="meridian-workflow-artifact__description">
        <FigureSentence
          parts={[
            byteFigurePart("wire", reply.manifest.size),
            " · version ",
            { wire: formatCount(reply.versionNumber) },
          ]}
        />
        {" · "}
        <SaveArtifact
          bridge={bridge}
          sessionId={reply.manifest.sessionId}
          manifest={reply.manifest}
          name={props.label}
        />
      </p>
      {body.kind === "picture" ? (
        <ArtifactPicture
          className="meridian-workflow-artifact__picture"
          bytes={body.bytes}
          alt={
            reply.pdfPreview === undefined
              ? props.label
              : `Page 1 of ${formatCount(reply.pdfPreview.pageCount)}`
          }
        />
      ) : (
        <>
          {body.isBinary ? <span>Binary file · bytes</span> : null}
          {page !== 0 || body.hasNext ? (
            <div className="meridian-workflow-artifact__paging">
              <ActionButton disabled={page === 0} onClick={() => turnPage(page - 1)}>
                Previous
              </ActionButton>
              Page {formatCount(page + 1)}
              <ActionButton disabled={!body.hasNext} onClick={() => turnPage(page + 1)}>
                Next
              </ActionButton>
            </div>
          ) : null}
          <pre key={page} className="meridian-workflow-artifact__contents" tabIndex={0}>
            {body.text}
          </pre>
        </>
      )}
    </>
  );
}
