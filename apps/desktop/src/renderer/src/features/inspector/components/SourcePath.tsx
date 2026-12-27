import { useState } from "react";
import type { FilePathRef } from "#shared/preload-api.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";

/** Main grants a file token for each path the provider listing offers to open. */
export type SourceFiles = Readonly<Record<string, FilePathRef>> | undefined;

/** The path stays text in the renderer. Open passes its token to the selected editor. */
export function SourcePath({
  path,
  fileRefs,
}: {
  readonly path: string;
  readonly fileRefs: SourceFiles;
}): React.JSX.Element {
  const { native } = usePlatformBridge();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const file = fileRefs?.[path];
  async function open(): Promise<void> {
    if (file === undefined || !native.openInEditor) return;
    setBusy(true);
    setFailure(undefined);
    try {
      await native.openInEditor(file);
    } catch (error) {
      setFailure(
        refusedActWords("open file", coerceToRefusal(error, "inspector", "file-not-opened")),
      );
    } finally {
      setBusy(false);
    }
  }
  return (
    <div className="meridian-inspection__source">
      <WireFigure value={path} truncate />
      {native.openInEditor && (
        <button
          type="button"
          className="meridian-clickable-word"
          disabled={busy || file === undefined}
          aria-label={"Open " + path}
          onClick={() => void open()}
        >
          Open
        </button>
      )}
      {native.openInEditor && (file === undefined || failure !== undefined) ? (
        <AnnouncedLine
          element="div"
          politeness="assertive"
          className="meridian-inspection__note"
          words={failure ?? "Couldn't open file · File unavailable"}
        />
      ) : null}
    </div>
  );
}
