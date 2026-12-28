import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { missingWorkingFolderRefusal } from "#renderer/lib/code-words.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { ReviewComparison } from "#renderer/store/review-comparison.js";
import type { ReviewDestination, ReviewFile } from "#renderer/store/session/composer-requests.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { comparisonReadFailure, readComparison } from "./comparison.js";
import { heldIdAsWireId } from "../wire/identifiers.js";
import { readSessionWorkspace, type InspectedCheckout } from "./workspace.js";

/** Header, held notes and transcript compete for one open. A later press wins. */
export function openReview(
  bridge: PlatformBridge,
  session: SessionStore,
  frame: WindowStore,
  owner: AbortSignal,
  destination: Exclude<ReviewDestination, { readonly value: unknown }>,
  options?: ReviewPress & { refresh: () => void },
): Promise<Refusal | undefined> {
  return frame.paneOpenRequests.readFileOpen(session.sessionId, owner, async (signal) => {
    const checkout = await readSessionWorkspace(bridge, session.sessionId, { signal });
    if (isReadAbandoned(signal) || options?.isCurrent() === false) return;
    if (checkout.status === "refused") return checkout.refusal;
    if (!checkout.value) {
      options?.refresh();
      return missingWorkingFolderRefusal();
    }
    // Historical opening events can contain the host's original repository casing.
    // The service still verifies this page, its host kind and its number together.
    if (typeof destination === "object") {
      const { request } = destination;
      const address = URL.parse(request.url);
      if (address) {
        address.search = "";
        address.hash = "";
        address.pathname = address.pathname.toLowerCase().replace(/\/+$/u, "");
        destination = { request: { ...request, url: address.href } };
      }
    }
    showReview(frame, session, checkout.value, destination, options);
  });
}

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
  const reply = await readComparison(bridge, { sessionId, scope: "changes", checkout }, signal);
  if (isReadAbandoned(signal)) return;
  if (reply.status === "refused") return reply.refusal;
  let file: ReviewFile | undefined;
  let found: number | undefined;
  if (changeCandidate) {
    try {
      found = await reply.value.find(changeCandidate, signal);
    } catch (error) {
      reply.value.release();
      return isReadAbandoned(signal) ? undefined : comparisonReadFailure(error);
    }
    if (isReadAbandoned(signal)) return;
  }
  if (changeCandidate && found !== undefined) {
    file = { path: changeCandidate, ordinal: found, changeOnly: true };
  } else if (checked) {
    file = { path: checked.path, line: checked.line, changeOnly: false };
  } else if (changeCandidate !== undefined) {
    reply.value.release();
    return unavailableFile();
  }
  return showSelectedChanges(frameStore, session, reply.value, file);
}

/** Address the pane and subsequent refreshes to the checkout that supplied this comparison. */
export function showSelectedChanges(
  frameStore: WindowStore,
  session: SessionStore,
  value: ReviewComparison,
  file?: ReviewFile,
): Refusal | undefined {
  const { checkout } = value;
  if (!checkout) {
    value.release();
    return comparisonReadFailure();
  }
  showReview(
    frameStore,
    session,
    { kind: "workspace", id: checkout.workspaceId },
    { value, checkout, ...(file && { file }) },
  );
  return undefined;
}

/** Deliver the requested tab and its checkout to the same session, including on first open. */
function showReview(
  frame: WindowStore,
  session: SessionStore,
  checkout: InspectedCheckout,
  destination: ReviewDestination,
  press?: ReviewPress,
): void {
  const deliver = (): void => {
    session.composerRequests.review(destination);
    const { sessionsTrackList } = frame.getState();
    if (sessionsTrackList !== undefined) frame.toggleSessionsTrackList(sessionsTrackList);
  };
  // A header press can still expire during restore. Closing the list earlier
  // would move focus to the rail before the layout can check the opener.
  if (!press) deliver();
  frame.paneOpenRequests.request({
    sessionId: session.sessionId,
    address: { kind: "diff", entity: checkout },
    ...(typeof destination === "object" &&
      "value" in destination && {
        onDiscard: () => session.composerRequests.discardReview(destination),
      }),
    ...(press && { restoreFocus: press.restoreFocus, isCurrent: press.isCurrent, onTake: deliver }),
  });
}

/** The header press must still own the open at checkout and again after layout restore. */
interface ReviewPress {
  readonly isCurrent: () => boolean;
  readonly restoreFocus: () => void;
}
