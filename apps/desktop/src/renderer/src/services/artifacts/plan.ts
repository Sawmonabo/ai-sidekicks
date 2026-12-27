import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";

import type { DaemonReply } from "../daemon/reply.js";
import { readArtifactPayload, type ArtifactReadCall } from "./payload-read.js";

/** The stored Markdown with its original provenance, or an artifact that cannot be read as text. */
export type StoredPlan =
  | { readonly kind: "plan"; readonly manifest: ArtifactManifest; readonly text: string }
  | { readonly kind: "unavailable"; readonly manifest: ArtifactManifest };

/** Read the whole plan from the session's artifact, including every payload window. */
export async function readStoredPlan(
  read: ArtifactReadCall,
  artifactId: ArtifactId,
): Promise<DaemonReply<StoredPlan>> {
  const result = await readArtifactPayload(read, artifactId);
  if (result.status === "refused") return result;
  const { reply, content } = result.value;
  return {
    status: "served",
    value:
      content.status === "text"
        ? { kind: "plan", manifest: reply.manifest, text: content.text }
        : { kind: "unavailable", manifest: reply.manifest },
  };
}
