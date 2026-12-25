import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ReviewFile } from "#renderer/store/session/composer-requests.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { callDaemon } from "../reply.js";
import { heldIdAsWireId } from "../wire/identifiers.js";

/** Missing and outside names are indistinguishable at the press. */
export function unavailableFile(): Refusal {
  return refuse("transcript", "file.unavailable", "This file isn't available in this session.");
}

/** Read once before replacing the current pane. A deleted path or a symlink's literal name
 * can only select a matching change. Only a checked regular file may open on its own. */
export async function openChanges(
  bridge: PlatformBridge,
  session: SessionStore,
  frameStore: WindowStore,
  signal: AbortSignal,
  checkout: ReviewCheckout,
  changeCandidate?: string,
  checked?: TranscriptFile,
): Promise<Refusal | undefined> {
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);
  const reply = await callDaemon(
    bridge,
    "git.diff.read",
    { sessionId, scope: "changes", checkout },
    { signal },
  );
  if (isReadAbandoned(signal)) return;
  if (reply.status === "refused") return reply.refusal;
  let file: ReviewFile | undefined;
  if (changeCandidate && reply.value.files.some((item) => item.path === changeCandidate)) {
    file = { path: changeCandidate, changeOnly: true };
  } else if (checked) {
    file = { path: checked.path, line: checked.line, changeOnly: false };
  } else if (changeCandidate !== undefined) {
    return unavailableFile();
  }
  session.composerRequests.review({ ...reply, checkout, ...(file && { file }) });
  frameStore.paneOpenRequests.request({
    sessionId,
    address: { kind: "diff", entity: { kind: "workspace", id: checkout.workspaceId } },
  });
}
