import "./StoredFile.css";

import { useCallback, useState } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { formatCount, formatDateTime } from "#renderer/lib/wire/figures.js";
import type { WorkerPort } from "#renderer/lib/worker-port.js";
import { readArtifactPayload } from "#renderer/services/artifacts/payload-read.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { LineComparison, VersionPair } from "./comparison.js";
import { FileLines, type FileComparison } from "./FileLines.js";
import { FileActions } from "../FileActions.js";
import ComparisonScript from "./comparison.js?worker";

/** A session's saved file, always comparing with its own predecessor, independent of Git. */
export function StoredFile({
  bridge,
  artifactId,
  name,
  line,
  sessionId,
}: StoredFileProps): React.JSX.Element {
  const [selection, setSelection] = useState<{
    number: number;
    count: number;
    name: string | undefined;
  }>();
  const [compare, setCompare] = useState(false);
  const read = useCallback(
    (signal: AbortSignal) => readVersion({ bridge, artifactId }, selection?.number, signal),
    [bridge, artifactId, selection],
  );
  const { reply, retry } = useDaemonRead(read);
  const file = reply?.status === "served" ? reply.value : undefined;
  const version = file ?? selection;
  const title = file?.path ?? name ?? version?.name;
  const locale = useClockLocale();
  const clock = useClock();
  function step(direction: number): void {
    if (version === undefined) return;
    setSelection({ number: version.number + direction, count: version.count, name: version.name });
    setCompare(false);
  }
  return (
    <div className="meridian-stored-file">
      <div className="meridian-stored-file__path">
        {title && <WireFigure value={title} truncate />}
        {file?.path && <FileActions path={file.path} sessionId={sessionId} line={line} />}
      </div>
      {version && (
        <div className="meridian-stored-file__versions">
          <button
            type="button"
            aria-label="Previous version"
            disabled={version.number <= 1}
            onClick={() => step(-1)}
          >
            ‹
          </button>
          <span>
            Version {formatCount(version.number)} of {formatCount(version.count)}
          </span>
          <button
            type="button"
            aria-label="Next version"
            disabled={version.number >= version.count}
            onClick={() => step(1)}
          >
            ›
          </button>
          {file && <WireFigure value={formatDateTime(file.createdAt, locale)} />}
          {version.number > 1 && (
            <button
              type="button"
              aria-pressed={compare}
              onClick={() => setCompare((value) => !value)}
            >
              Compare
            </button>
          )}
        </div>
      )}
      {reply?.status === "refused" ? (
        <Nothing
          kind="error"
          placement="block"
          title="Couldn't load file"
          action={<TryAgainButton onPress={retry} />}
          attempt={reply.refusal}
        />
      ) : file === undefined ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : file.text === undefined ? (
        <p>{NO_PREVIEW_LINE}</p>
      ) : compare ? (
        <CompareVersions
          bridge={bridge}
          artifactId={artifactId}
          current={file.text}
          name={title}
          line={line}
          previousNumber={file.number - 1}
        />
      ) : (
        <FileLines name={title} line={line} current={file.text} />
      )}
    </div>
  );
}

interface StoredFileProps {
  readonly bridge: PlatformBridge;
  readonly artifactId: ArtifactId;
  readonly sessionId: string | undefined;
  readonly line: number | undefined;
  readonly name: string | undefined;
}

interface FileVersion {
  readonly path: string | undefined;
  readonly name: string | undefined;
  readonly createdAt: string;
  readonly number: number;
  readonly count: number;
  readonly text: string | undefined;
}

async function readVersion(
  { bridge, artifactId }: Pick<StoredFileProps, "bridge" | "artifactId">,
  version: number | undefined,
  signal: AbortSignal,
): Promise<DaemonReply<FileVersion>> {
  const result = await readArtifactPayload(
    (params) => callDaemon(bridge, "artifact.read", params, { signal }),
    artifactId,
    version,
  );
  if (result.status === "refused") return result;
  const { reply, content } = result.value;
  const fileName = reply.manifest.metadata["fileName"];
  return {
    status: "served",
    value: {
      path: reply.workspacePath,
      name: typeof fileName === "string" ? fileName : undefined,
      createdAt: reply.manifest.createdAt,
      number: reply.versionNumber,
      count: reply.versionCount,
      text:
        reply.manifest.metadata["mediaType"] !== "inode/directory" &&
        content.status === "text" &&
        !content.text.includes("\0")
          ? content.text
          : undefined,
    },
  };
}

function CompareVersions({
  bridge,
  artifactId,
  current,
  name,
  line,
  previousNumber,
}: Pick<StoredFileProps, "bridge" | "artifactId" | "line" | "name"> & {
  readonly current: string;
  readonly previousNumber: number;
}): React.JSX.Element {
  const clock = useClock();
  const read = useCallback(
    async (signal: AbortSignal): Promise<DaemonReply<FileComparison | undefined>> => {
      const result = await readVersion({ bridge, artifactId }, previousNumber, signal);
      if (result.status === "refused") return result;
      const previous = result.value.text;
      const previousName = result.value.path ?? result.value.name;
      if (previous === undefined || signal.aborted) return { status: "served", value: undefined };
      return new Promise((resolve) => {
        const worker: WorkerPort<VersionPair, LineComparison> = new ComparisonScript();
        const stop = (): void => {
          signal.removeEventListener("abort", stop);
          worker.terminate();
        };
        signal.addEventListener("abort", stop, { once: true });
        worker.onmessage = ({ data }) => {
          stop();
          resolve({ status: "served", value: { previous, previousName, ...data } });
        };
        const failed = (): void => {
          stop();
          resolve({
            status: "refused",
            refusal: refuse("artifacts", "comparison-failed", "Couldn't compare these versions."),
          });
        };
        worker.onerror = failed;
        worker.onmessageerror = failed;
        worker.postMessage({ current, previous });
      });
    },
    [bridge, artifactId, current, previousNumber],
  );
  const { reply, retry } = useDaemonRead(read);
  if (!reply) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (reply.status === "refused")
    return (
      <Nothing
        kind="error"
        placement="block"
        title="Couldn't load file"
        action={<TryAgainButton onPress={retry} />}
        attempt={reply.refusal}
      />
    );
  return reply.value === undefined ? (
    <p>{NO_PREVIEW_LINE}</p>
  ) : (
    <FileLines name={name} line={line} current={current} comparison={reply.value} />
  );
}
