import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";

import type { DaemonReply } from "../daemon/reply.js";
import {
  readArtifactPayload,
  type ArtifactReadCall,
  type SelectedArtifact,
} from "./payload-read.js";

/** The stored Markdown with its original provenance, or an artifact that cannot be read as text. */
export type StoredPlan = SelectedArtifact &
  ({ readonly kind: "plan"; readonly text: string } | { readonly kind: "unavailable" });

/** Read the whole plan from the session's artifact, including every payload window. */
export async function readStoredPlan(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
): Promise<DaemonReply<StoredPlan>> {
  const result = await readArtifactPayload(read, artifactId);
  if (result.status === "refused") return result;
  const {
    reply: { manifest, versionNumber },
    content,
  } = result.value;
  return {
    status: "served",
    value:
      content.status === "text"
        ? { kind: "plan", manifest, versionNumber, text: content.text }
        : { kind: "unavailable", manifest, versionNumber },
  };
}
