import { ACCOUNT_SIGN_IN_UNFINISHED } from "@ai-sidekicks/contracts/account/sign-in";
import type { ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { failedActWords, refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { SIGN_IN_START_LIMIT } from "../sign-in/tracker.js";

/** The same control starts a new account or renews one the provider signed in before. */
export function ProviderSignInButton(props: {
  readonly label: string;
  readonly isSigningIn: boolean;
  readonly canRestart: boolean;
  readonly isReplaced: boolean;
  readonly refusal: Refusal | undefined;
  readonly onPress: () => void;
}): ReactNode {
  const { refusal } = props;
  return (
    <div className="meridian-settings-page__state">
      <button
        type="button"
        className="meridian-settings-page__action meridian-settings-page__action--primary meridian-action-button"
        disabled={props.isSigningIn && !props.canRestart}
        onClick={props.onPress}
      >
        {props.canRestart ? "Sign in again" : props.isSigningIn ? "Signing in…" : props.label}
      </button>
      {props.isReplaced ? (
        <InlineRefusal code="sign-in-unfinished" detail={ACCOUNT_SIGN_IN_UNFINISHED} />
      ) : refusal === undefined ? null : (
        <InlineRefusal
          code={refusal.code}
          isQuiet
          detail={signInRefusalWords(refusal, props.isSigningIn)}
        />
      )}
    </div>
  );
}

function signInRefusalWords(refusal: Refusal, isSigningIn: boolean): string {
  if (refusal === SIGN_IN_START_LIMIT) return failedActWords("sign in", refusal.detail);
  if (refusal.code === "provider.account.signInUnsupported") {
    return "Couldn't sign in · Not available for this account";
  }
  return refusedActWords(isSigningIn ? "cancel sign-in" : "sign in", refusal);
}
