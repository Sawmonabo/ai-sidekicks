import "./ProviderSignInCard.css";

import { ACCOUNT_SIGN_IN_UNFINISHED } from "@ai-sidekicks/contracts/account/sign-in";
import { type ReactNode, useLayoutEffect, useRef } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
import { DerivedFigure } from "#renderer/components/DerivedFigure/DerivedFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import { SignInCodeForm } from "#renderer/features/settings/components/SignInCodeForm.js";
import { useOpenSignInPage } from "#renderer/features/settings/hooks/useOpenSignInPage.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { formatElapsedClock, formatWireString } from "#renderer/lib/wire/figures.js";
import { useTimeLeft } from "#renderer/services/platform/hooks/useTimeLeft.js";
import type { ProviderSignInCodeRequest } from "#renderer/services/provider-accounts/deliveries.js";
import type { ProviderSignInCodeCall, ProviderSignInFlowState } from "../sign-in/flow.js";
import { SIGN_IN_PRIMARY_CLASS } from "./ProviderSignInButton.js";

const BROWSER_REMEDY = "Copy the address and paste it into a browser";
const BROWSER_HINT = "If no tab opens, copy the address and paste it into a browser";

const RECOVERY_WORDS = {
  codeNotSent: "Code wasn't sent",
  reopened: "Sign-in status unknown",
  settling: "Finishing sign-in",
} as const;

/** Guides a provider sign-in. The account registry reports whether it succeeded. */
export function ProviderSignInCard(props: SignInCardProps): ReactNode {
  const { flow, onSignInAgain } = props;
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
  return <SignInInProgress key={flow.attempt.attemptId} {...props} flow={flow} />;
}

interface SignInCardProps<Flow extends ProviderSignInFlowState = ProviderSignInFlowState> {
  readonly flow: Flow;
  readonly prompt: ProviderSignInCodeRequest | undefined;
  readonly submit: ProviderSignInCodeCall;
  readonly onCodeNotFound: (prompt: ProviderSignInCodeRequest) => void;
  readonly onCancel: () => void;
  readonly onSignInAgain: () => void;
}

/** The live card. Its own component so the countdown and the browser hand-off run as hooks. */
function SignInInProgress(
  props: SignInCardProps<Extract<ProviderSignInFlowState, { kind: "live" | "canceling" }>>,
): ReactNode {
  const { flow, prompt, onCancel, onSignInAgain } = props;
  const { attempt, recovery } = flow;
  const isCanceling = flow.kind === "canceling";
  const isEnding = isCanceling || recovery === "settling";
  const openButton = useRef<HTMLButtonElement>(null);
  // The initiating button became disabled. Move focus only on this attempt's first mount,
  // before the browser handoff and only if the person hasn't chosen another control.
  useLayoutEffect(() => {
    const button = openButton.current;
    if (!button) return;
    const doc = button.ownerDocument;
    if (doc.hasFocus() && doc.activeElement === doc.body) button.focus();
  }, []);
  const timeLeftMilliseconds = useTimeLeft(
    attempt.userCode === undefined ? undefined : attempt.expiresAt,
  );
  const { refusal, openSignInPage, isOpening, hasOpened } = useOpenSignInPage({
    attemptId: attempt.attemptId,
    address: attempt.verificationUri,
    openAutomatically: !isEnding && !flow.hasShownChallenge,
  });
  const announce = useAnnounce();
  // A successful handoff cannot tell us whether a tab appeared. Say the fallback once,
  // after the handoff, without reading the address or either kind of sign-in code.
  useAnnounceWhenChanged(
    !isCanceling && !recovery && !refusal && hasOpened ? BROWSER_HINT : undefined,
    "polite",
    { isStanding: flow.hasShownChallenge },
  );
  return (
    <div className="meridian-accounts__signin">
      <div className="meridian-settings-sign-in__panel" role="group" aria-label="Browser sign-in">
        {recovery && (
          <AnnouncedLine
            element="p"
            className="meridian-settings-page__aside"
            words={RECOVERY_WORDS[recovery]}
            politeness={recovery === "codeNotSent" ? "assertive" : "polite"}
          />
        )}
        <div className="meridian-settings-page__actions">
          <button
            type="button"
            ref={isCanceling || recovery || flow.hasShownChallenge ? undefined : openButton}
            className={
              isOpening || isEnding
                ? "meridian-settings-page__action meridian-action-button meridian-action-button--compact"
                : SIGN_IN_PRIMARY_CLASS
            }
            disabled={isEnding}
            aria-disabled={isOpening || isEnding}
            onClick={openSignInPage}
          >
            Open the sign-in page
            <Glyph name="external" />
          </button>
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={isCanceling}
            onClick={onCancel}
          >
            Cancel
          </button>
        </div>
        {refusal === undefined ? (
          <p className="meridian-settings-page__aside">{BROWSER_HINT}</p>
        ) : (
          <p className="meridian-settings-page__aside meridian-settings-page__state--failed">
            <InlineRefusal {...refusal} remedyWords={BROWSER_REMEDY} />
            {" · "}
            {BROWSER_REMEDY}
          </p>
        )}
        <div className="meridian-settings-sign-in__row">
          <SignInAddress
            address={attempt.verificationUri}
            copyLabel="Copy address"
            copyLook="outline"
            onCopy={(outcome) =>
              announce(COPY_OUTCOME_WORDS[outcome], outcome === "failed" ? "assertive" : "polite")
            }
          />
        </div>
        {attempt.userCode === undefined ? null : (
          <div className="meridian-settings-page__actions">
            <p className="meridian-settings-page__aside">
              {timeLeftMilliseconds === 0 ? null : "Enter this code on the sign-in page "}
              <WireFigure value={attempt.userCode} />
            </p>
            {timeLeftMilliseconds === undefined
              ? null
              : renderTimeLeft(
                  timeLeftMilliseconds,
                  recovery || isCanceling ? undefined : onSignInAgain,
                )}
          </div>
        )}
        {!isCanceling && prompt?.attemptId === attempt.attemptId && (
          <SignInCodeForm
            scope={prompt}
            rowClassName="meridian-settings-sign-in__row"
            attemptId={attempt.attemptId}
            submit={props.submit}
            onNotFound={() => props.onCodeNotFound(prompt)}
            mismatch="Couldn't finish sign-in · Paste the full code from this sign-in"
          />
        )}
      </div>
    </div>
  );
}

/**
 * The time beside the code, or once it has run out, `Code expired` with
 * `Sign in again`, which is said as it appears; the button beside it is not read out.
 */
function renderTimeLeft(timeLeftMilliseconds: number, onSignInAgain?: () => void): ReactNode {
  if (timeLeftMilliseconds > 0) {
    return (
      <p className="meridian-settings-page__aside">
        Code expires in{" "}
        <DerivedFigure text={formatElapsedClock(timeLeftMilliseconds, undefined, "live")} />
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
      {CODE_EXPIRED_SENTENCE}
      {onSignInAgain && (
        <>
          {" · "}
          <TryAgainButton word="Sign in again" onPress={onSignInAgain} />
        </>
      )}
    </AnnouncedLine>
  );
}

/** What the timer says once the code has run out. */
const CODE_EXPIRED_SENTENCE = "Code expired";
