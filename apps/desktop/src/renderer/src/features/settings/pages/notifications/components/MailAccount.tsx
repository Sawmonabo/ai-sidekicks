import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { NOTIFICATION_CONTROLS } from "../controls.js";
import type { AttentionMailSignIn } from "@ai-sidekicks/contracts/attention";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useMailAccount } from "../hooks/useMailAccount.js";

/** The sign-in field shown in place of a password when Microsoft handles the mail. */
export function MailAccount(props: {
  readonly bridge: PlatformBridge;
  readonly sendTo: string;
  readonly signIn: AttentionMailSignIn;
  readonly refresh: () => void;
  readonly disabled?: boolean | undefined;
  readonly onSignOut?: (() => void) | undefined;
}): React.JSX.Element {
  const account = useMailAccount(props.bridge, props.sendTo, props.refresh, props.onSignOut);
  const isPending = account.afterCursor !== undefined;
  const isSignedIn = props.signIn === "signedIn";
  const signInAvailable = !isPending && !isSignedIn && !props.disabled && !account.isBusy;
  const control = NOTIFICATION_CONTROLS.microsoft;
  const failure =
    account.failure ??
    account.streamFailure ??
    (account.browserAddress === undefined ? undefined : "Couldn't open the browser");
  const status = isPending
    ? "The sign-in opened in the default browser."
    : isSignedIn
      ? "Signed in"
      : undefined;
  const words = failure ?? status;
  return (
    <div
      className="meridian-settings-page__actions"
      {...(signInAvailable ? {} : settingsControlAnchor(control, "self"))}
      role="group"
      aria-label={control.label}
    >
      {words === undefined || (isPending && account.isBusy) ? null : (
        <AnnouncedLine
          element="span"
          className={
            failure === undefined
              ? "meridian-settings-page__state"
              : "meridian-settings-page__state meridian-settings-page__state--failed"
          }
          words={words}
          politeness={failure === undefined ? "polite" : "assertive"}
        />
      )}
      {account.browserAddress === undefined ? null : (
        <SignInAddress address={account.browserAddress} />
      )}
      <button
        {...(signInAvailable ? settingsControlAnchor(control) : {})}
        type="button"
        className="meridian-settings-page__action meridian-action-button"
        disabled={props.disabled || account.isBusy}
        onClick={() => {
          if (isPending || isSignedIn) {
            void account.signOut();
          } else {
            void account.start();
          }
        }}
      >
        {isPending
          ? "Cancel"
          : isSignedIn
            ? "Sign out"
            : props.signIn === "refused"
              ? "Sign in again"
              : control.label}
      </button>
    </div>
  );
}
