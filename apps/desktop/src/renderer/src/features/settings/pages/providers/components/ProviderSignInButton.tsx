import { SIGN_IN_LABEL } from "../targets.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { ACCOUNT_SIGN_IN_UNFINISHED } from "@ai-sidekicks/contracts/account/sign-in";
import type { ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { failedActWords, refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { SIGN_IN_START_LIMIT } from "../sign-in/tracker.js";

/** The primary action moves from starting sign-in to opening the browser. */
export const SIGN_IN_PRIMARY_CLASS =
  "meridian-settings-sign-in__primary meridian-action-button meridian-action-button--compact meridian-accent-fill";

/** The same control starts a new account or renews one the provider signed in before. */
export function ProviderSignInButton(props: {
  readonly control: SettingsControl | undefined;
  readonly isSigningIn: boolean;
  readonly canRestart: boolean;
  readonly isReplaced: boolean;
  readonly refusal: Refusal | undefined;
  readonly onPress: () => void;
}): ReactNode {
  const { refusal, control } = props;
  const pending = props.isSigningIn && !props.canRestart;
  return (
    <div
      className="meridian-settings-page__state"
      {...(pending && control ? settingsControlAnchor(control, "self") : {})}
    >
      <button
        type="button"
        className={
          props.isSigningIn || props.canRestart
            ? "meridian-settings-page__action meridian-action-button"
            : SIGN_IN_PRIMARY_CLASS
        }
        disabled={pending}
        {...(!pending && control ? settingsControlAnchor(control) : {})}
        onClick={props.onPress}
      >
        {props.canRestart
          ? "Sign in again"
          : props.isSigningIn
            ? "Signing in…"
            : (control?.label ?? SIGN_IN_LABEL)}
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
