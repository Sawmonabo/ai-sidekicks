import { APP_LINK_SCHEME } from "@ai-sidekicks/contracts/app-link/target";
import { webAddressFault } from "@ai-sidekicks/contracts/web-address/rule";

const LOCAL_HOST = /(?:localhost\.?|127(?:\.\d+){3}|\[::1?\]|0\.0\.0\.0)/iu;
const LOCAL_HOST_NAME = new RegExp(`^${LOCAL_HOST.source}$`, "iu");
const SERVER_SUFFIX = /:\d+\b(?:[/?#][^\s<>"'`]*)?/u;
const LOOPBACK_TEXT = new RegExp(LOCAL_HOST.source + SERVER_SUFFIX.source, "iu");
const WEB_TEXT = /https?:\/\/[^\s<>"'`]+/iu;
const LOOPBACK = new RegExp(`^${LOOPBACK_TEXT.source}$`, "iu");

/** Match HTTP links and printed local servers while leaving email addresses intact. */
export const PRINTED_ADDRESS: RegExp = new RegExp(
  `(?<![\\w./@-])(?:${WEB_TEXT.source}|${LOOPBACK_TEXT.source})`,
  "giu",
);

/** Output addresses on a local development server can open in the project's preview. */
export function isLocalServer(address: URL): boolean {
  return LOCAL_HOST_NAME.test(address.hostname);
}

/** The share lookup always uses the machine's original port. Never transfer credentials
 * from the machine's loopback to a different listener or browser origin. */
export function localServerPort(address: URL): number | undefined {
  if (
    webAddressFault(address) !== null ||
    !isLocalServer(address) ||
    address.username ||
    address.password
  )
    return undefined;
  return address.port ? Number(address.port) : address.protocol === "https:" ? 443 : 80;
}

/** A loopback server can be written without its scheme in prose or a named link. */
export function webDestination(address: string): string {
  return LOOPBACK.test(address) ? `http://${address}` : address;
}

/**
 * The browser recognizes a root-level name with a line suffix as a URL scheme.
 * Reserve actual protocols and loopback addresses for the link reader.
 */
export function isFileDestination(address: string): boolean {
  if (!address || address.includes("://") || LOOPBACK.test(address)) return false;
  if (/^[^@/\\\s]+@[^/\\\s]+$/u.test(address)) return false;
  if (!address.includes(":") || /^[a-z]:[\\/]/iu.test(address)) return true;
  if (
    /^(?:https?|file|data|javascript|vbscript|mailto|tel|ftp|localhost):/iu.test(address) ||
    address.toLowerCase().startsWith(`${APP_LINK_SCHEME}:`)
  ) {
    return false;
  }
  return !URL.canParse(address) || /^[a-z][a-z\d+.-]*:\d+(?::\d+)?$/iu.test(address);
}

/** Leave sentence punctuation outside a printed address, keeping pairs within the name. */
export function printedLinkText(candidate: string): string {
  let end = 0;
  let parentheses = 0;
  let brackets = 0;
  let braces = 0;
  for (let index = 0; index < candidate.length; index += 1) {
    const character = candidate.charAt(index);
    if (".,;:!?".includes(character)) continue;
    if (character === "(") parentheses += 1;
    if (character === "[") brackets += 1;
    if (character === "{") braces += 1;
    if (character === ")") {
      if (!parentheses) continue;
      parentheses -= 1;
    }
    if (character === "]") {
      if (!brackets) continue;
      brackets -= 1;
    }
    if (character === "}") {
      if (!braces) continue;
      braces -= 1;
    }
    end = index + 1;
  }
  return candidate.slice(0, end);
}
