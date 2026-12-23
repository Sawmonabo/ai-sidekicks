import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import { useRef, useState, type FormEvent, type ReactNode } from "react";

import {
  IDLE_TOKEN_REGISTRATION,
  submitTokenRegistration,
  type ProviderAccountRegisterCall,
  type TokenRegistrationOutcome,
} from "../../sign-in/flow.js";
import { TokenField } from "./TokenField.js";
import type { SecretsPlace } from "../../secrets-place.js";
import { RegistrationOutcomeLine } from "../RegistrationOutcomeLine.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";

/**
 * The field a token or API-key account whose login expired takes its freshly minted token in.
 *
 * It replaces the sealed token on the same account, so the account keeps its identity, its spend
 * and its history. The field is write-only like the registration form's: masked, read once in
 * the submit handler, cleared there, and never held in state.
 */
export function TokenResupplyForm(props: {
  readonly account: ProviderAccount;
  readonly offered: boolean;
  readonly register: ProviderAccountRegisterCall;
  /** A service handoff can fail after storing the token. Read the account after either outcome. */
  readonly onSettled: () => void;
  /** Where the service keeps the token, which the lines under the field name. */
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const { account, register, onSettled, secretsPlace } = props;
  const tokenInput = useRef<HTMLInputElement>(null);
  const [outcome, setOutcome] = useState<TokenRegistrationOutcome>(IDLE_TOKEN_REGISTRATION);
  const [submittedAt, setSubmittedAt] = useState(account.credentialGeneration);
  const replaced =
    account.healthState === "authenticated" && account.credentialGeneration === submittedAt + 1;
  const failed =
    outcome.kind === "refused" && (replaced || account.credentialGeneration === submittedAt);
  const saved =
    outcome.kind === "registered" &&
    outcome.account.credentialGeneration === account.credentialGeneration;

  // Keep the in-flight attempt and any refused handoff on the row after readiness changes.
  if (!props.offered && outcome.kind !== "submitting" && !failed) {
    return saved ? <RegistrationOutcomeLine outcome={outcome} secretsPlace={secretsPlace} /> : null;
  }

  const onSubmit = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    const nonInteractiveToken = takeWriteOnlyValue(tokenInput.current);
    setSubmittedAt(account.credentialGeneration);
    setOutcome({ kind: "submitting" });
    // The account's own provider and billing mode, which the request carries beside the
    // selector; `accountId` makes it a replacement and never a second account, so the account
    // keeps its name.
    void submitTokenRegistration(register, {
      provider: account.provider,
      billingMode: account.billingMode,
      accountId: account.accountId,
      nonInteractiveToken,
    }).then((settled) => {
      setOutcome(settled);
      onSettled();
    });
  };

  return (
    <form className="meridian-accounts__resupply" onSubmit={onSubmit}>
      <TokenField provider={account.provider} inputRef={tokenInput} secretsPlace={secretsPlace} />
      <span className="meridian-accounts__resupply-actions">
        <button
          type="submit"
          className={
            "meridian-settings-page__action " +
            "meridian-settings-page__action--primary meridian-action-button"
          }
          disabled={outcome.kind === "submitting"}
        >
          Register
        </button>
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          disabled={outcome.kind === "submitting"}
          onClick={() => {
            // Leaves the field empty and the slot under it clear; the remedy stays where it is.
            takeWriteOnlyValue(tokenInput.current);
            setOutcome(IDLE_TOKEN_REGISTRATION);
          }}
        >
          Cancel
        </button>
      </span>
      {failed && replaced ? (
        <InlineRefusal
          isQuiet
          code={outcome.refusal.code}
          detail="Credential saved, but the account update didn’t finish. Paste it again to retry."
          attempt={outcome.refusal}
        />
      ) : failed || saved ? (
        <RegistrationOutcomeLine outcome={outcome} secretsPlace={secretsPlace} />
      ) : null}
    </form>
  );
}
