import type { ProviderAccountSignInResponse } from "@ai-sidekicks/contracts/provider/account/sign-in";
import type { ReactNode } from "react";

import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatDuration, formatWireString } from "#renderer/lib/wire/figures.js";
import { useOpenSignInPage } from "../hooks/useOpenSignInPage.js";
import { useSignInTimeLeft } from "../hooks/useSignInTimeLeft.js";
import type { ProviderSignInCodeRequest } from "#renderer/services/provider-accounts/deliveries.js";
import { SignInCodeForm } from "./SignInCodeForm.js";
import type { ProviderSignInCodeCall, ProviderSignInFlowState } from "../sign-in/flow.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";

/**
 * What a person needs to finish the provider's own sign-in: the code, the line under it saying how
 * long it has left, or once it has expired `Sign in again`, which starts the same account's
 * sign-in afresh, `Open the sign-in page` with the address beside it in a read-only field, and
 * `Cancel`; or, where it did not finish,
 * that line with the provider's own reason, the row's `Sign in` still there to start again.
 *
 * It is no verdict about the account: whether the account ended up signed in is the registry's to
 * say. The address opens in the system browser where the provider opened none itself, and is
 * drawn always, so a browser that did not open is not a dead end.
 */
export function ProviderSignInCard(props: {
  readonly flow: ProviderSignInFlowState;
  readonly prompt: ProviderSignInCodeRequest | undefined;
  readonly submit: ProviderSignInCodeCall;
  readonly onCancel: () => void;
  readonly onSignInAgain: () => void;
}): ReactNode {
  const { flow, onCancel, onSignInAgain } = props;
  if (flow.kind === "idle" || flow.kind === "starting") {
    return null;
  }
  if (flow.kind === "expired") return renderTimeLeft(0, onSignInAgain);
  if (flow.kind === "unfinished") {
    return (
      <AnnouncedLine
        element="div"
        className="meridian-settings-page__state meridian-settings-page__state--failed"
        words={
          flow.failureReason === undefined
            ? SIGN_IN_UNFINISHED_SENTENCE
            : `${SIGN_IN_UNFINISHED_SENTENCE} ${formatWireString(flow.failureReason)}`
        }
        politeness="assertive"
      >
        <p>{SIGN_IN_UNFINISHED_SENTENCE}</p>
        {flow.failureReason === undefined ? null : (
          <p className="meridian-settings-page__aside">
            <WireFigure value={flow.failureReason} />
          </p>
        )}
      </AnnouncedLine>
    );
  }
  return (
    <SignInInProgress
      key={flow.attempt.attemptId}
      attempt={flow.attempt}
      prompt={props.prompt}
      submit={props.submit}
      isCanceling={flow.kind === "canceling"}
      onCancel={onCancel}
      onSignInAgain={onSignInAgain}
    />
  );
}

/** The live card. Its own component so the countdown and the browser hand-off run as hooks. */
function SignInInProgress(props: {
  readonly attempt: ProviderAccountSignInResponse;
  readonly isCanceling: boolean;
  readonly prompt: ProviderSignInCodeRequest | undefined;
  readonly submit: ProviderSignInCodeCall;
  readonly onCancel: () => void;
  readonly onSignInAgain: () => void;
}): ReactNode {
  const { attempt, isCanceling, onCancel, onSignInAgain } = props;
  const timeLeftMilliseconds = useSignInTimeLeft(attempt.expiresAt);
  const { refusal, openSignInPage } = useOpenSignInPage(attempt);
  return (
    <div className="meridian-accounts__signin">
      {attempt.userCode === undefined ? null : (
        <p className="meridian-settings-page__state">
          <WireFigure value={attempt.userCode} />
        </p>
      )}
      {attempt.userCode === undefined || timeLeftMilliseconds === undefined
        ? null
        : renderTimeLeft(timeLeftMilliseconds, onSignInAgain)}
      <p className="meridian-settings-page__state">
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          onClick={openSignInPage}
        >
          Open the sign-in page
        </button>{" "}
        <SignInAddress address={attempt.verificationUri} />
      </p>
      {refusal === undefined ? null : (
        // No live role: the refusal announces itself through the app's announcer.
        <p className="meridian-settings-page__state meridian-settings-page__state--failed">
          <InlineRefusal {...refusal} />
        </p>
      )}
      {!isCanceling && props.prompt?.attemptId === attempt.attemptId && (
        <SignInCodeForm prompt={props.prompt} submit={props.submit} />
      )}
      <button
        type="button"
        className="meridian-settings-page__action meridian-action-button"
        disabled={isCanceling}
        onClick={onCancel}
      >
        Cancel
      </button>
    </div>
  );
}

/**
 * The line under the code: how long it has left, or once it has run out, `Code expired` with
 * `Sign in again`, which is said as it appears; the button beside it is not read out.
 */
function renderTimeLeft(timeLeftMilliseconds: number, onSignInAgain: () => void): ReactNode {
  if (timeLeftMilliseconds > 0) {
    return (
      <p className="meridian-settings-page__aside">
        Code expires in <DerivedFigure text={formatDuration(timeLeftMilliseconds)} />
      </p>
    );
  }
  return (
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__aside"
      words={CODE_EXPIRED_SENTENCE}
      politeness="assertive"
    >
      {CODE_EXPIRED_SENTENCE} · <TryAgainButton word="Sign in again" onPress={onSignInAgain} />
    </AnnouncedLine>
  );
}

/** What a sign-in that ended without signing in says, above the provider's own reason. */
export const SIGN_IN_UNFINISHED_SENTENCE = "Sign-in did not finish";

/** What the line under the code says once the code has run out. */
const CODE_EXPIRED_SENTENCE = "Code expired";
