import type { AttentionMailSignIn } from "@ai-sidekicks/contracts/attention";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import { useMailAccount } from "../hooks/useMailAccount.js";

/** The sign-in field shown in place of a password when Microsoft handles the mail. */
export function MailAccount(props: {
  readonly sendTo: string;
  readonly signIn: AttentionMailSignIn;
  readonly refresh: () => void;
  readonly disabled?: boolean | undefined;
  readonly onSignOut?: (() => void) | undefined;
}): React.JSX.Element {
  const account = useMailAccount(props.sendTo, props.refresh, props.onSignOut);
  const isPending = account.afterCursor !== undefined;
  const isSignedIn = props.signIn === "signedIn";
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
    <div className="meridian-settings-page__actions">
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
              : "Sign in with Microsoft"}
      </button>
    </div>
  );
}
