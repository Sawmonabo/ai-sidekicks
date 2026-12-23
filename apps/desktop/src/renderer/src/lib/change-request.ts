import type { GitHostKind } from "@ai-sidekicks/contracts/git/hosting";

/** The whole session uses the vocabulary of its host. */
export function requestWords(kind: GitHostKind | undefined): {
  readonly name: string;
  readonly short: string;
  readonly prefix: string;
  readonly service: string;
} {
  return kind === "gitlab"
    ? { name: "Merge request", short: "MR", prefix: "!", service: "GitLab" }
    : { name: "Pull request", short: "PR", prefix: "#", service: "GitHub" };
}
