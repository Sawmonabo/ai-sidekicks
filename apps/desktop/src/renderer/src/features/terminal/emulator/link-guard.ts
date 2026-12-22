import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";

/** Normalizes printed and program-marked terminal links through the app's web address rule. */
export function allowedTerminalLinkHref(text: string): string | undefined {
  const parsed = URL.parse(text);
  return parsed && webAddressFault(parsed) === null ? parsed.href : undefined;
}
