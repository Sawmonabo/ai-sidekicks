import type { GitSettledPayload } from "@ai-sidekicks/contracts/git/local";

import { requestWords } from "#renderer/lib/change-request.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";
import type { SystemMessageContent } from "./content.js";

/** Describe the recorded outcome even when the session has since moved to another branch. */
export function gitSystemMessage(row: ProjectedTranscriptRow): SystemMessageContent {
  const payload = row.payload as unknown as GitSettledPayload;
  switch (payload.cause) {
    case "committed":
      return {
        label: "Committed",
        commit: {
          commitId: payload.commitId,
          shortId: payload.shortId,
          subject: payload.subject,
        },
      };
    case "pushed":
      return { label: "Pushed" };
    case "pulled":
      return { label: "Pulled" };
    case "failed":
      return { label: `${payload.action} failed`, lastLines: payload.detail };
    case "pullRequestOpened":
    case "reviewPosted": {
      const { hostKind, requestNumber: number, requestUrl: url } = payload;
      const { short, prefix } = requestWords(hostKind);
      const request = `${short} ${prefix}${number}`;
      const label =
        payload.cause === "pullRequestOpened"
          ? `${request} opened`
          : {
              approve: `${request} approved`,
              comment: `Commented on ${request}`,
              requestChanges: `Changes requested on ${request}`,
            }[payload.verdict];
      return url === undefined ? { label } : { label, request: { hostKind, number, url } };
    }
  }
}
