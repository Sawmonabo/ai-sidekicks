import type { SaveDialogOptions, SaveDialogResult } from "#shared/preload-api.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { isSavedFolder } from "#renderer/lib/wire/artifact.js";
import type { SelectedArtifact } from "#renderer/services/artifacts/payload-read.js";
import { answerLost, callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";

/** The displayed version owns the native picker or the browser's download. */
export function SaveArtifact({
  bridge,
  sessionId,
  selected,
  name,
}: {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly selected: SelectedArtifact;
  readonly name: string;
}): React.JSX.Element | null {
  const { manifest, versionNumber } = selected;
  const scope = useReadScope(
    bridge,
    JSON.stringify([
      sessionId,
      manifest.id,
      manifest.sessionId,
      versionNumber,
      manifest.digest,
      manifest.size,
    ]),
  );
  const { value, publish } = useSubjectScopedState<"idle" | "busy" | Refusal>(
    scope,
    undefined,
    () => "idle",
  );
  if (isSavedFolder(manifest) || (!bridge.files && !bridge.native.showSaveDialog)) return null;

  async function save(): Promise<void> {
    if (value === "busy") return;
    const press = scope.openRound();
    if (!press.isCurrent) return;
    publish("busy");
    const sourceName = manifest.metadata["fileName"];
    const suggestedName = lastPathSegment(typeof sourceName === "string" ? sourceName : name);
    if (bridge.files) {
      try {
        await bridge.files.saveArtifact(
          bridge,
          heldIdAsWireId(sessionId),
          selected,
          suggestedName,
          press.signal,
        );
        press.settle(() => publish("idle"));
      } catch {
        press.settle(() =>
          publish(refuse("artifacts", "save-failed", "Couldn’t save a copy. Try again.")),
        );
      }
      return;
    }
    if (!bridge.native.showSaveDialog) return;
    const artifact: NonNullable<SaveDialogOptions["artifact"]> = {
      sessionId: heldIdAsWireId(sessionId),
      artifactId: manifest.id,
    };
    let chosen: SaveDialogResult;
    try {
      chosen = await bridge.native.showSaveDialog({ suggestedName, artifact });
    } catch {
      press.settle(() =>
        publish(refuse("artifacts", "save-dialog", "Couldn’t open the save dialog.")),
      );
      return;
    }
    if (!press.isCurrent) return;
    if (!chosen) {
      publish("idle");
      return;
    }
    const reply = await callDaemon(bridge, "artifact.export", {
      ...artifact,
      filePath: chosen.ref,
    });
    press.settle(() => {
      if (reply.status === "served") {
        publish("idle");
        return;
      }
      const detail = answerLost(reply)
        ? "Couldn’t confirm the save. Check the destination before trying again."
        : reply.refusal.code === "artifact.notFound"
          ? "This version is no longer available."
          : "Couldn’t save a copy. Try another name or folder.";
      publish(refuse("artifacts", reply.refusal.code, detail));
    });
  }

  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        aria-disabled={value === "busy"}
        aria-busy={value === "busy"}
        onClick={() => void save()}
      >
        Save a copy
      </button>
      {typeof value === "object" && <InlineRefusal {...value} attempt={value} isQuiet />}
    </>
  );
}
