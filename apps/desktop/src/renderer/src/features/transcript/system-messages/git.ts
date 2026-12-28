import type { GitSettledPayload } from "@ai-sidekicks/contracts/git/local";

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
    case "pullRequestOpened":
      return {
        request: {
          hostKind: payload.hostKind,
          url: payload.requestUrl,
          number: payload.requestNumber,
        },
        label: `${payload.hostKind === "gitlab" ? "MR !" : "PR #"}${payload.requestNumber} opened`,
      };
    case "failed":
      return { label: `${payload.action} failed`, lastLines: payload.detail };
    case "reviewPosted": {
      const request = `${payload.hostKind === "gitlab" ? "MR !" : "PR #"}${payload.requestNumber}`;
      return {
        label: {
          approve: `${request} approved`,
          comment: `Commented on ${request}`,
          requestChanges: `Changes requested on ${request}`,
        }[payload.verdict],
      };
    }
  }
}
