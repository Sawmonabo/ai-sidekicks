import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";

/** A saved folder has a manifest and no file content to open or compare. */
export function isSavedFolder(manifest: ArtifactManifest): boolean {
  return manifest.metadata["mediaType"] === "inode/directory";
}
