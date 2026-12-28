import "./StoredFile.css";

import { useCallback, useState } from "react";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { FileReadFailure } from "#renderer/components/Nothing/FileReadFailure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { artifactSave } from "#renderer/services/artifacts/save.js";
import { SaveArtifact } from "#renderer/components/SaveArtifact/SaveArtifact.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { formatCount, formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSavedFilePresence } from "../../hooks/useSavedFilePresence.js";
import { FileLines } from "./FileLines.js";
import { readVersion, VersionComparison, type FileVersion } from "./version-reader.js";
import { FileActions } from "../FileActions.js";
import { FilePathLabel } from "../FilePathLabel.js";

/** A session's saved file, always comparing with its own predecessor, independent of Git. */
export function StoredFile({
  bridge,
  artifactId,
  name,
  line,
  session,
}: StoredFileProps): React.JSX.Element {
  const [selection, setSelection] =
    useState<Pick<FileVersion, "number" | "count" | "name" | "path">>();
  const [latestCount, setLatestCount] = useState(0);
  const [compare, setCompare] = useState(false);
  const clock = useClock();
  const read = useCallback(
    (signal: AbortSignal) => readVersion(bridge, artifactId, selection?.number, clock, signal),
    [bridge, artifactId, selection, clock],
  );
  const { reply, retry } = useDaemonRead(read);
  const file = reply?.status === "served" ? reply.value : undefined;
  const failure = reply?.status === "refused" ? reply.refusal : file?.failure;
  const version = file ?? selection;
  // The file and its controls share one artifact group. New writes advance only its count.
  const count = Math.max(version?.count ?? 0, latestCount);
  const title = version?.path ?? name ?? version?.name;
  const locale = useClockLocale();
  function step(direction: number): void {
    if (version === undefined) return;
    setSelection({
      number: version.number + direction,
      count,
      name: version.name,
      path: version.path,
    });
    setCompare(false);
  }
  return (
    <div className="meridian-stored-file">
      <div className="meridian-stored-file__path">
        {title && <FilePathLabel path={title} />}
        {version?.path &&
          (session ? (
            <SavedPathActions
              bridge={bridge}
              session={session}
              path={version.path}
              id={artifactId}
              line={line}
              onVersionCount={setLatestCount}
            />
          ) : (
            <FileActions path={version.path} />
          ))}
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
            Version {formatCount(version.number)} of {formatCount(count)}
          </span>
          <button
            type="button"
            aria-label="Next version"
            disabled={version.number >= count}
            onClick={() => step(1)}
          >
            ›
          </button>
          {file && (
            <WireFigure
              value={formatDateTime(file.manifest.createdAt, locale)}
              hoverLabel={formatZonedDateTime(file.manifest.createdAt, locale)}
            />
          )}
          {file && session && !failure && (
            <SaveArtifact
              action={artifactSave(
                bridge,
                session.sessionId,
                { manifest: file.manifest, versionNumber: file.number },
                title ?? "file",
              )}
            />
          )}
          {version.number > 1 && (
            <button
              type="button"
              aria-pressed={compare}
              disabled={failure !== undefined}
              onClick={() => setCompare((value) => !value)}
            >
              Compare
            </button>
          )}
        </div>
      )}
      {failure ? (
        <FileReadFailure failure={failure} retry={version ? () => step(0) : retry} />
      ) : file === undefined ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : file.pages === undefined ? (
        <p>{NO_PREVIEW_LINE}</p>
      ) : compare ? (
        <CompareVersions bridge={bridge} file={file} name={title} line={line} />
      ) : (
        <FileLines name={title} line={line} current={file.pages} />
      )}
    </div>
  );
}

interface StoredFileProps {
  readonly bridge: PlatformBridge;
  readonly artifactId: ArtifactId;
  readonly session: SessionStore | undefined;
  readonly line: number | undefined;
  readonly name: string | undefined;
}

// One path watch spans the whole group. Stepping, retrying a payload or
// comparing never renews the live editor grant for a changed file.
function SavedPathActions({
  bridge,
  session,
  path,
  id,
  line,
  onVersionCount,
}: Pick<StoredFileProps, "bridge" | "line"> & {
  readonly session: SessionStore;
  readonly path: string;
  readonly id: ArtifactId;
  readonly onVersionCount: (count: number) => void;
}): React.JSX.Element {
  const { current, retry } = useSavedFilePresence(bridge, session, id, path, onVersionCount);
  const fileRef = current?.kind === "current" ? current.fileRef : undefined;
  const status = current === undefined ? undefined : current.kind === "deleted" ? "Deleted" : null;
  useAnnounceWhenChanged(status, "polite", { isReadSettlement: true });
  return (
    <>
      {status && <span>{status}</span>}
      {current?.kind === "changed" && (
        <button type="button" className="meridian-clickable-word" onClick={retry}>
          Reload
        </button>
      )}
      <FileActions path={path} fileRef={fileRef} line={line} reload={retry} />
      {current?.kind === "failed" && (
        <InlineRefusal
          code={current.refusal.code}
          detail="Couldn’t check the file in the chat folder."
          attempt={current.refusal}
          onTryAgain={retry}
        />
      )}
    </>
  );
}

function CompareVersions({
  bridge,
  file,
  name,
  line,
}: Pick<StoredFileProps, "bridge" | "line" | "name"> & {
  readonly file: FileVersion;
}): React.JSX.Element {
  const clock = useClock();
  const read = useCallback(
    (signal: AbortSignal) => VersionComparison.read(bridge, file, line, clock, signal),
    [bridge, file, line, clock],
  );
  const { reply, retry } = useDaemonRead(read);
  if (!reply) return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  if (reply.status === "refused") return <FileReadFailure failure={reply.refusal} retry={retry} />;
  return reply.value === undefined || file.pages === undefined ? (
    <p>{NO_PREVIEW_LINE}</p>
  ) : (
    <FileLines name={name} line={line} current={file.pages} comparison={reply.value} />
  );
}
