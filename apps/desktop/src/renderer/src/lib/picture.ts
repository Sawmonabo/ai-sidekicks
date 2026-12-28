import type { ArtifactPictureSize } from "@ai-sidekicks/contracts/artifacts/operations";
import type { DaemonReply } from "./wire/reply.js";

/** A cancelable read of a checked picture revision, shared by inline and pane readers. */
export type PictureRead = (signal: AbortSignal) => Promise<DaemonReply<ReviewPicture>>;

/** The header reserves space. Inline display and quick look read the same revision. */
export interface ProjectPicture {
  readonly revision: string;
  readonly size: ArtifactPictureSize;
  readonly read: PictureRead;
}

/** A comparison supplies one original or replacement, or the two together. */
interface ReviewPicture {
  readonly bytes: Uint8Array;
  readonly before?: Uint8Array | undefined;
}
