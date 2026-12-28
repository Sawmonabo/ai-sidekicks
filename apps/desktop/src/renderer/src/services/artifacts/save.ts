import type { SaveDialogOptions, SaveDialogResult } from "#shared/preload-api.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { isSavedFolder } from "#renderer/lib/wire/artifact.js";
import type { SelectedArtifact } from "./payload-read.js";
import { answerLost, callDaemon } from "../daemon/reply.js";
import { heldIdAsWireId } from "../daemon/wire/identifiers.js";
import type { PlatformBridge } from "../platform/bridge.js";
import type { ArtifactSaveAction } from "#renderer/components/SaveArtifact/SaveArtifact.js";
import type { ReadRound } from "#renderer/lib/reads/scope.js";

/** Bind the displayed version to a native save dialog or a browser download. */
export function artifactSave(
  bridge: PlatformBridge,
  sessionId: string,
  selected: SelectedArtifact,
  name: string,
): ArtifactSaveAction {
  const { manifest, versionNumber } = selected;
  return {
    subject: bridge,
    key: JSON.stringify([
      sessionId,
      manifest.id,
      manifest.sessionId,
      versionNumber,
      manifest.digest,
      manifest.size,
    ]),
    save:
      isSavedFolder(manifest) || (!bridge.files && !bridge.native.showSaveDialog)
        ? undefined
        : save,
  };

  async function save(press: ReadRound): Promise<Refusal | undefined> {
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
      } catch {
        return refuse("artifacts", "save-failed", "Couldn’t save a copy · Try again");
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
      return refuse("artifacts", "save-dialog", "Couldn’t open the save dialog");
    }
    if (!press.isCurrent || !chosen) return;
    const reply = await callDaemon(bridge, "artifact.export", {
      ...artifact,
      filePath: chosen.ref,
    });
    if (reply.status === "served") return;
    const detail = answerLost(reply)
      ? "Save unconfirmed · Check the destination before retrying"
      : reply.refusal.code === "artifact.notFound"
        ? "Version no longer available"
        : "Couldn’t save a copy · Try another name or folder";
    return refuse("artifacts", reply.refusal.code, detail);
  }
}
