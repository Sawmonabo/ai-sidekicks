import { ACCOUNT_SIGN_IN_UNFINISHED } from "@ai-sidekicks/contracts/account/sign-in";
import type { ProviderAccountSignInResponse } from "@ai-sidekicks/contracts/provider/account/sign-in";
import type { ReactNode } from "react";

import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import { SignInCodeForm } from "#renderer/features/settings/components/SignInCodeForm.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatDuration, formatWireString } from "#renderer/lib/wire/figures.js";
import { useOpenSignInPage } from "#renderer/features/settings/hooks/useOpenSignInPage.js";
import { useSignInTimeLeft } from "../hooks/useSignInTimeLeft.js";
import type { ProviderSignInCodeRequest } from "#renderer/services/provider-accounts/deliveries.js";
import type { ProviderSignInCodeCall, ProviderSignInFlowState } from "../sign-in/flow.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";

/** Guides a provider sign-in. The account registry reports whether it succeeded. */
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
            ? ACCOUNT_SIGN_IN_UNFINISHED
            : `${ACCOUNT_SIGN_IN_UNFINISHED} ${formatWireString(flow.failureReason)}`
        }
        politeness="assertive"
      >
        <p>{ACCOUNT_SIGN_IN_UNFINISHED}</p>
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
  const { refusal, openSignInPage, isOpening } = useOpenSignInPage({
    attemptId: attempt.attemptId,
    address: attempt.verificationUri,
    openAutomatically: !attempt.isBrowserOpenedByProvider,
  });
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
          disabled={isOpening}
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
        <SignInCodeForm
          scope={props.prompt}
          attemptId={attempt.attemptId}
          submit={props.submit}
          mismatch="Couldn't finish sign-in · Code belongs to another sign-in"
        />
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

/** What the line under the code says once the code has run out. */
const CODE_EXPIRED_SENTENCE = "Code expired";
