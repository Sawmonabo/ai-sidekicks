import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { tokenControl } from "../../targets.js";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { useId, useRef, useState, type FormEvent, type ReactNode } from "react";

import { RegistrationOutcomeLine } from "../RegistrationOutcomeLine.js";
import { TokenField } from "./TokenField.js";
import type { SecretsPlace } from "../../secrets-place.js";
import {
  IDLE_TOKEN_REGISTRATION,
  nameRefusalLine,
  readRegistrationFields,
  submitTokenRegistration,
  type ProviderAccountRegisterCall,
  type TokenRegistrationOutcome,
} from "../../sign-in/flow.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import { useProviderName } from "#renderer/store/providers/hooks/useProviderName.js";

/**
 * `Paste a token instead`: a name and one masked field for a credential the person minted at
 * `provider`, opened by that control and closed by `Cancel`.
 *
 * The token field is write-only by construction: it is read from its own ref in the submit
 * handler, put on the request, and cleared in the same block. It is never a `useState` member
 * or a `FormData` entry, so no devtools inspection or crash report can capture it, and the
 * registration reply carries no token member to echo. `type="password"` keeps the value off
 * the screen; the ref keeps it out of renderer state; they guard against different observers.
 */
export function TokenRegistrationForm(props: {
  readonly register: ProviderAccountRegisterCall;
  /** The provider the pasted token was minted at; the form sits under its name. */
  readonly provider: ProviderId;
  /** The accounts already registered, whose names a new one must differ from per provider. */
  readonly accounts: readonly ProviderAccount[];
  /** Where the service keeps the token, which the lines under the field name. */
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const { register, provider, accounts, secretsPlace } = props;
  const providerName = useProviderName(provider);
  const control = tokenControl(provider, providerName);
  const nameFieldId = useId();
  const nameRefusalId = useId();
  const displayLabelInput = useRef<HTMLInputElement>(null);
  const [isOpen, setIsOpen] = useState(false);
  const tokenInput = useRef<HTMLInputElement>(null);
  const [outcome, setOutcome] = useState<TokenRegistrationOutcome>(IDLE_TOKEN_REGISTRATION);

  if (!isOpen) {
    return (
      <button
        {...settingsControlAnchor(control)}
        type="button"
        className="meridian-settings-page__action meridian-action-button"
        onClick={() => {
          setIsOpen(true);
        }}
      >
        {control.label}
      </button>
    );
  }

  const onSubmit = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    // The ordinary fields are read and judged before the token is touched, so a form that
    // cannot be sent leaves the credential where the person put it; `required` accepts a name
    // of spaces.
    const reading = readRegistrationFields(
      { displayLabel: displayLabelInput.current?.value ?? "", provider, providerName },
      accounts,
    );
    if (reading.kind === "refused") {
      setOutcome({ kind: "refused", refusal: reading.refusal });
      return;
    }
    // Read once, sent once, cleared immediately, and only on the path that dispatches; nothing
    // above this handler holds the value.
    const nonInteractiveToken = takeWriteOnlyValue(tokenInput.current);
    setOutcome({ kind: "submitting" });
    void submitTokenRegistration(register, { ...reading.fields, nonInteractiveToken }).then(
      setOutcome,
    );
  };

  // A refused name is answered under the `Name` field, every other refusal in the slot below.
  const nameRefusal =
    outcome.kind === "refused" ? nameRefusalLine(outcome.refusal, providerName) : undefined;

  return (
    <form
      {...settingsControlAnchor(control)}
      className="meridian-accounts__register"
      onSubmit={onSubmit}
    >
      <label htmlFor={nameFieldId} className="meridian-form__label">
        Name
      </label>
      <input
        className="meridian-form__input"
        id={nameFieldId}
        ref={displayLabelInput}
        type="text"
        required
        aria-invalid={nameRefusal !== undefined}
        aria-describedby={nameRefusal === undefined ? undefined : nameRefusalId}
      />
      {nameRefusal === undefined ? null : (
        <AnnouncedLine
          element="p"
          id={nameRefusalId}
          className="meridian-settings-page__state meridian-settings-page__state--failed"
          words={nameRefusal}
          politeness="assertive"
          // A second press refused the same way is a new refusal, said again.
          attempt={outcome.kind === "refused" ? outcome.refusal : undefined}
        />
      )}

      <TokenField provider={provider} inputRef={tokenInput} secretsPlace={secretsPlace} />
      <span className="meridian-accounts__register-actions">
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
          onClick={() => {
            setIsOpen(false);
            setOutcome(IDLE_TOKEN_REGISTRATION);
          }}
        >
          Cancel
        </button>
      </span>
      <RegistrationOutcomeLine
        outcome={nameRefusal === undefined ? outcome : IDLE_TOKEN_REGISTRATION}
        secretsPlace={secretsPlace}
      />
    </form>
  );
}
