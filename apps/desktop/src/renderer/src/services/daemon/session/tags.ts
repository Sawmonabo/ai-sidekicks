import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type { SessionTagListResponse } from "@ai-sidekicks/contracts/session/tags";
import { validateTag, type Tag } from "@ai-sidekicks/contracts/tag";
import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon, unwrapDaemonReply } from "../reply.js";

/** The same tag rule as the session verbs, with a repair beside the field. */
export function tagProblem(value: string): string | undefined {
  if (validateTag(value)) return undefined;
  return validateTag.errors?.[0]?.keyword === "maxLength"
    ? "Try a shorter tag"
    : "Use a name without spaces at each level, like billing/stripe";
}

/** Read each page after the last returned tag, even if that spelling disappears mid-read. */
export async function tagsInUse(bridge: PlatformBridge, signal: AbortSignal): Promise<Tag[]> {
  const tags: Tag[] = [];
  let afterTag: Tag | undefined;
  for (;;) {
    const page: SessionTagListResponse = unwrapDaemonReply(
      await callDaemon(bridge, "session.tag.list", afterTag === undefined ? {} : { afterTag }, {
        signal,
      }),
    );
    // A page may be too large for a single spread into push().
    for (const tag of page.tags) tags.push(tag);
    if (!page.hasMore) return tags;
    const last = page.tags.at(-1);
    if (last === undefined || (afterTag !== undefined && foldName(last) === foldName(afterTag))) {
      throw new RefusalError(
        refuse("inspector", "reply-unreadable", "Couldn't read tag suggestions"),
      );
    }
    afterTag = last;
  }
}
