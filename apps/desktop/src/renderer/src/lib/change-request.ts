import type { ChangeRequestTarget } from "@ai-sidekicks/contracts/git/links";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";
import type {
  ChangeRequestIdentity,
  ChangeRequestSummary,
  GitHostKind,
} from "@ai-sidekicks/contracts/git/hosting";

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

/** The same short identifier follows a request from a menu to its receipt. */
export function requestLabel(kind: GitHostKind | undefined, number: number): string {
  const { short, prefix } = requestWords(kind);
  return `${short} ${prefix}${number}`;
}

/** A branch shortcut only opens a request the hosting reader identified in full. */
export function requestIdentity(
  hostKind: GitHostKind | undefined,
  summary: ChangeRequestSummary | undefined,
): ChangeRequestIdentity | undefined {
  return hostKind && summary?.url
    ? { hostKind, number: summary.number, url: summary.url }
    : undefined;
}

/** Display the owning host and repository, including subgroups on self-hosted services. */
export function requestRepository(request: ChangeRequestIdentity): string {
  const url = URL.parse(request.url);
  if (!url) return request.url;
  return (
    url.host +
    url.pathname
      .split("/")
      .slice(0, request.hostKind === "gitlab" ? -3 : -2)
      .join("/")
  );
}

/** Parse host shorthand or a web address. The daemon resolves and verifies the exact repository. */
export function linkTarget(input: string): ChangeRequestTarget | undefined {
  const text = input.trim();
  if (/^[#!]?[0-9]+$/u.test(text)) {
    const number = Number(text.replace(/^[#!]/u, ""));
    return Number.isSafeInteger(number) && number > 0 ? { kind: "number", number } : undefined;
  }
  const address = URL.parse(text);
  if (address && webAddressFault(address) === null && !address.username && !address.password)
    return { kind: "url", url: text };
  return undefined;
}
