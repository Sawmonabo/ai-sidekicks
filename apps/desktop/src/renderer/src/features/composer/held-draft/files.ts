import type { SessionDraftExtras } from "@ai-sidekicks/contracts/session/draft";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DraftFile } from "#renderer/services/daemon/session-draft.js";

/** Each named file belongs to the draft even while its details are being read. */
export interface HeldDraftReading {
  readonly extras: SessionDraftExtras;
  readonly files: readonly DraftFile[];
  readonly retryFiles?: (() => void) | undefined;
  readonly saveRefusal: ExtendedRefusal | undefined;
  readonly saveWasShown?: boolean;
}

/** One removable chip per reference, in the same order as the eventual message. */
export function draftFiles(reading: HeldDraftReading): readonly {
  artifactId: ArtifactId;
  file: DraftFile | undefined;
}[] {
  const summaries = new Map(reading.files.map((file) => [file.artifactId, file]));
  return (reading.extras.attachments ?? []).map((artifactId) => ({
    artifactId,
    file: summaries.get(artifactId),
  }));
}

/** A press must never include a file whose details the person cannot see. */
export function hasMissingFiles(reading: HeldDraftReading): boolean {
  return draftFiles(reading).some(({ file }) => file === undefined);
}
