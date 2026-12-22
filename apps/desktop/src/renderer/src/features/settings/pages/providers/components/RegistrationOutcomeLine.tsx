import type { KeychainRefusalCause } from "@ai-sidekicks/contracts/keychain";
import { PROVIDER_ACCOUNT_TOKEN_NOT_ACCEPTED_CODE } from "@ai-sidekicks/contracts/provider/account/sign-in";
import type { ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { readKeychainRefusalCause } from "#renderer/services/provider-accounts/refusal-details.js";
import { TOKEN_KEPT_WORDS, TOKEN_SAVED_WORDS, type SecretsPlace } from "../secrets-place.js";
import type { TokenRegistrationOutcome } from "../sign-in/flow.js";

const KEYCHAIN_REFUSAL_LINES: Readonly<Record<KeychainRefusalCause, string>> = {
  locked: "Couldn't register · Keychain locked",
  unavailable: "Couldn't register · Secrets cannot be opened",
};

/** The result of registering a token, updated as soon as the storage location is known. */
export function RegistrationOutcomeLine(props: {
  readonly outcome: TokenRegistrationOutcome;
  /** Where the service keeps a saved token, which the saved line names when it is known. */
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const { outcome } = props;
  // While the call is out, `Register` is disabled and the slot stays empty.
  if (outcome.kind === "idle" || outcome.kind === "submitting") {
    return null;
  }
  if (outcome.kind === "refused") {
    const keychainCause = readKeychainRefusalCause(outcome.refusal);
    const detail =
      keychainCause !== undefined
        ? KEYCHAIN_REFUSAL_LINES[keychainCause]
        : outcome.refusal.code === PROVIDER_ACCOUNT_TOKEN_NOT_ACCEPTED_CODE
          ? "Couldn't register · Token not accepted"
          : refusedActWords("register", outcome.refusal);
    return (
      <p className="meridian-settings-page__state meridian-settings-page__state--failed">
        <InlineRefusal isQuiet code={outcome.refusal.code} detail={detail} attempt={outcome} />
      </p>
    );
  }
  return (
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__state"
      words={
        props.secretsPlace === undefined
          ? TOKEN_SAVED_WORDS
          : TOKEN_KEPT_WORDS[props.secretsPlace].saved
      }
      politeness="polite"
    />
  );
}
