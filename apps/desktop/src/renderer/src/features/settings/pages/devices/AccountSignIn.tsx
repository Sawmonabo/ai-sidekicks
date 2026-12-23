import { useId, type ReactNode } from "react";
import {
  ACCOUNT_CREDENTIAL_STORE_UNAVAILABLE,
  ACCOUNT_MACHINE_KEY_CHANGED,
  ACCOUNT_PASSKEY_NOT_VERIFIED,
  ACCOUNT_RELAY_ADDRESS_MAX_LEN,
  ACCOUNT_RELAY_UNREACHABLE,
  ACCOUNT_SIGN_IN_CODE_MISMATCHED,
  ACCOUNT_SIGN_IN_CODE_RETRY,
  ACCOUNT_SIGN_IN_DECLINED,
  ACCOUNT_SIGN_IN_EXPIRED,
  ACCOUNT_SIGN_IN_REFUSED,
  ACCOUNT_SIGN_IN_UNFINISHED,
  UNUSED_SIGN_IN_DAYS,
  type AccountSignInFailureReason,
  type AccountSignOutCause,
} from "@ai-sidekicks/contracts/account/sign-in";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { REQUEST_UNSENDABLE_CODE } from "#shared/daemon/forwarding.js";
import { SignInAddress } from "../../components/SignInAddress.js";
import { SignInCodeForm } from "../../components/SignInCodeForm.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { DEVICES_CONTROLS } from "./controls.js";
import { useAccountSignIn, type AccountSignInReading } from "./hooks/useAccountSignIn.js";

/** Start a hosted sign-in or finish the one this computer is already waiting for. */
export function AccountSignIn(props: {
  readonly bridge: PlatformBridge;
  readonly state: AccountSignInReading;
}): ReactNode {
  const { state } = props;
  const { address, changeAddress, act, submit, browser, isPending, refusal } = useAccountSignIn(
    props.bridge,
    state,
  );
  const fieldError = useId();
  if (state.state === "signingIn") {
    return (
      <section
        className="meridian-settings-page__block"
        aria-label={DEVICES_CONTROLS.signIn.label}
        {...settingsControlAnchor(DEVICES_CONTROLS.signIn)}
      >
        {state.step === "finishing" ? (
          <AnnouncedLine element="p" className={STATUS} words="Signing in…" politeness="polite" />
        ) : (
          <>
            {browser.refusal !== undefined ? (
              <InlineRefusal {...browser.refusal} />
            ) : browser.hasOpened ? (
              <AnnouncedLine
                element="p"
                className={STATUS}
                words="The sign-in opened in the default browser"
                politeness="polite"
              />
            ) : null}
            <div className="meridian-settings-page__actions">
              <button
                type="button"
                className={ACTION}
                disabled={isPending || browser.isOpening}
                onClick={browser.openSignInPage}
              >
                Open the sign-in page
              </button>
              {browser.refusal !== undefined && <SignInAddress address={state.authorizationUrl} />}
            </div>
            <SignInCodeForm
              scope={props.bridge}
              attemptId={state.attemptId}
              disabled={isPending}
              submit={submit}
              mismatch={`${ACCOUNT_SIGN_IN_CODE_MISMATCHED} · ${ACCOUNT_SIGN_IN_CODE_RETRY}`}
            />
          </>
        )}
        <div className="meridian-settings-page__actions">
          <button type="button" className={ACTION} disabled={isPending} onClick={() => void act()}>
            Cancel
          </button>
          {refusal && (
            <InlineRefusal
              isQuiet
              code={refusal.code}
              detail={refusedActWords("cancel sign-in", refusal)}
            />
          )}
        </div>
      </section>
    );
  }

  const invalid =
    state.relayOrigin === null &&
    (refusal?.code === "account.relay.addressInvalid" || refusal?.code === REQUEST_UNSENDABLE_CODE);
  const cause = state.cause === undefined ? undefined : SIGN_OUT_CAUSES[state.cause];
  const last = state.lastAttempt;
  const reason =
    refusal !== undefined
      ? startRefusal(refusal)
      : last?.outcome === "failed"
        ? FAILURE_REASONS[last.reason]
        : undefined;
  const failure = reason === undefined ? ACCOUNT_SIGN_IN_EXPIRED : ACCOUNT_SIGN_IN_UNFINISHED;
  const retry = !isPending && !invalid && (last !== undefined || refusal !== undefined);
  return (
    <form
      className="meridian-settings-page__block"
      onSubmit={(event) => {
        event.preventDefault();
        void act();
      }}
    >
      {cause !== undefined && cause !== reason && (
        <AnnouncedLine element="p" className={STATUS} words={cause} politeness="polite" />
      )}
      {!retry && <p className={STATUS}>{DEVICES_CONTROLS.signIn.hint}</p>}
      {state.relayOrigin === null && (
        <label className="meridian-form__field" {...settingsControlAnchor(DEVICES_CONTROLS.relay)}>
          <span className="meridian-form__label">{DEVICES_CONTROLS.relay.label}</span>
          <input
            className="meridian-form__input meridian-form__input--wire"
            placeholder="relay.example.com"
            autoComplete="off"
            spellCheck={false}
            inputMode="url"
            maxLength={ACCOUNT_RELAY_ADDRESS_MAX_LEN}
            value={address}
            disabled={isPending}
            onChange={(event) => changeAddress(event.target.value)}
            aria-invalid={invalid}
            aria-describedby={invalid ? fieldError : undefined}
          />
        </label>
      )}
      {invalid && (
        <AnnouncedLine
          element="p"
          className={FAILED}
          id={fieldError}
          words="That is not a relay address"
          politeness="assertive"
        />
      )}
      <div {...settingsControlAnchor(DEVICES_CONTROLS.signIn)}>
        {retry ? (
          <AnnouncedLine
            element="div"
            className={FAILED}
            words={reason === undefined ? failure : `${failure} · ${reason}`}
            politeness="assertive"
          >
            {failure} · <TryAgainButton onPress={() => void act()} />
            {reason === undefined ? null : <div>{reason}</div>}
          </AnnouncedLine>
        ) : (
          <button
            type="submit"
            className={`${ACTION} meridian-settings-page__action--primary`}
            disabled={isPending}
          >
            {isPending ? "Signing in…" : DEVICES_CONTROLS.signIn.label}
          </button>
        )}
      </div>
    </form>
  );
}

const ACTION = "meridian-settings-page__action meridian-action-button";
const STATUS = "meridian-settings-page__state";
const FAILED = `${STATUS} meridian-settings-page__state--failed`;

const SIGN_OUT_CAUSES: Record<AccountSignOutCause, string> = {
  machineKeyChanged: ACCOUNT_MACHINE_KEY_CHANGED,
  unusedSignIn: `Signed out · Unused for ${formatCount(UNUSED_SIGN_IN_DAYS)} days`,
  reusedSignIn: "Signed out · Sign-in used in two places",
  machineRemoved: "Signed out · Removed from the account",
};

const FAILURE_REASONS: Record<AccountSignInFailureReason, string> = {
  declined: ACCOUNT_SIGN_IN_DECLINED,
  relayUnreachable: ACCOUNT_RELAY_UNREACHABLE,
  refused: ACCOUNT_SIGN_IN_REFUSED,
  credentialStoreUnavailable: ACCOUNT_CREDENTIAL_STORE_UNAVAILABLE,
  passkeyNotVerified: ACCOUNT_PASSKEY_NOT_VERIFIED,
  machineKeyChanged: ACCOUNT_MACHINE_KEY_CHANGED,
};

function startRefusal(refusal: Refusal): string {
  switch (refusal.code) {
    case "relay.connectionFailed":
      return ACCOUNT_RELAY_UNREACHABLE;
    case "relay.rateLimited":
      return "Too many sign-in attempts · Try again later";
    case "account.alreadySignedIn":
      return "This computer is already signed in";
    case "account.relay.notConfigured":
      return "Enter the relay address";
    default:
      return refusedActWords("sign in", refusal);
  }
}
