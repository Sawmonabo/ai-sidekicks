import type {
  AttentionDeliveryChannel,
  AttentionDeliveryOutcome,
} from "@ai-sidekicks/contracts/attention";
import { dateTimeFormatFor } from "#renderer/lib/intl-formatter-cache.js";
import { parseInstant } from "#renderer/lib/instant.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { quantity, UNREADABLE_FIGURE } from "#renderer/lib/wire/figures.js";

/** The service's two keychain refusal causes have different remedies. */
export function keychainWords(cause: string | undefined): string {
  return cause === "locked" ? "Keychain locked" : "Couldn’t open the keychain";
}

/** No credential can be used after a recipient or server change without another review. */
export const MAILBOX_CHANGED = "Mailbox changed · review the address and server";

/** None of a delivery request or the receiving server's prose belongs in a refusal. */
export function refusalWords(refusal: ExtendedRefusal): string {
  switch (refusal.code) {
    case "attention.webAddress.notAnAddress":
      return "Not a web address";
    case "attention.delivery.storeUnavailable":
      return keychainWords(refusal.cause);
    case "attention.delivery.notConfigured":
      return refusal.cause === "mailboxChanged"
        ? MAILBOX_CHANGED
        : "Finish setting up this delivery first";
    default:
      return "Background service couldn’t complete the request";
  }
}

/** A test describes only that attempt. Automatic delivery keeps a separate status line. */
export function outcomeWords(
  outcome: AttentionDeliveryOutcome | null,
  channel: AttentionDeliveryChannel,
  microsoft: boolean,
  locale: string,
  test: boolean,
): string {
  if (outcome === null) return "Nothing sent yet";
  const instant = parseInstant(outcome.at);
  const time =
    instant.kind === "malformed"
      ? UNREADABLE_FIGURE
      : dateTimeFormatFor("clockMinute", locale).format(instant.epochMilliseconds);
  const web = channel === "webAddress";
  if (outcome.result === "delivered") {
    if (test) {
      return web
        ? outcome.httpStatus === null
          ? "Sent"
          : `Sent · HTTP ${outcome.httpStatus}`
        : `Sent at ${time}`;
    }
    const date =
      instant.kind === "malformed"
        ? UNREADABLE_FIGURE
        : dateTimeFormatFor("monthDay", locale).format(instant.epochMilliseconds);
    return `Last sent ${date} at ${time}`;
  }
  const reason = failureReason(outcome, web, microsoft);
  if (test) {
    return outcome.result === "storeUnavailable" || outcome.result === "notEncrypted"
      ? `Nothing sent · ${reason}`
      : reason;
  }
  const lost = outcome.undelivered;
  const count = web && lost > 0 ? ` · ${quantity(lost, "undelivered message")}` : "";
  return `${web ? "Not delivered" : "Not sent"} at ${time} · ${reason}${count}`;
}

function failureReason(
  outcome: AttentionDeliveryOutcome,
  web: boolean,
  microsoft: boolean,
): string {
  const smtp = outcome.smtpCode === undefined ? "" : ` (SMTP ${outcome.smtpCode})`;
  switch (outcome.result) {
    case "storeUnavailable":
      switch (outcome.cause) {
        case "secretMissing":
          return "Signing secret missing · Make a new secret";
        case "secretDamaged":
          return "Signing secret damaged · Make a new secret";
        default:
          return web || outcome.cause === "locked"
            ? keychainWords(outcome.cause)
            : "Secrets unavailable";
      }
    case "signInRefused":
      return microsoft && outcome.smtpCode === undefined
        ? "Mail server refused sign-in · Organization may block sending from other apps"
        : `Mail server refused sign-in${smtp} · Use an app password for Gmail or iCloud`;
    case "notEncrypted":
      return `Couldn’t establish an encrypted connection${smtp}`;
    case "refused":
      if (web)
        return outcome.httpStatus === null
          ? "Address refused the message"
          : `Address refused the message · HTTP ${outcome.httpStatus}`;
      return outcome.stage === "address"
        ? `Delivery refused before the message was sent${smtp}`
        : `Mail server refused the message${smtp}`;
    case "timedOut":
      return web ? "No response in 15 seconds" : "No response from mail server";
    case "unreachable":
      return web ? "Couldn’t reach the address" : "No response from mail server";
    case "delivered":
      throw new Error("A delivery has no failure reason.");
  }
}
