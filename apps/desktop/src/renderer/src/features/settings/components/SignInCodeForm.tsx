import type { SignInCodeSubmitStatus } from "@ai-sidekicks/contracts/sign-in-attempt";
import { useId, useLayoutEffect, useRef, type FormEvent, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";

const CODE_PROMPT = "Paste the code the sign-in page shows";

/** Keep a code only for the same attempt and prompt, even across repeated status frames. */
export function SignInCodeForm<AttemptId extends string>(props: {
  readonly attemptId: AttemptId;
  /** The prompt's owner, or the prompt itself when an attempt can ask more than once. */
  readonly scope: object;
  readonly disabled?: boolean | undefined;
  /** Keep the prompt above the field in a compact row with its submit button. */
  readonly rowClassName?: string;
  readonly submit: (request: {
    attemptId: AttemptId;
    code: string;
  }) => Promise<{ readonly status: SignInCodeSubmitStatus }>;
  readonly mismatch: string;
  /** A provider prompt may have ended without a notice while disconnected. */
  readonly onNotFound?: () => void;
}): ReactNode {
  const { scope, attemptId, submit } = props;
  const failureId = useId();
  const fieldId = useId();
  const field = useRef<HTMLInputElement>(null);
  const latch = useGenerationLatch();
  const { value, publish } = useSubjectScopedState<Submission>(scope, attemptId, () => "waiting");
  useLayoutEffect(() => {
    if (field.current !== null) field.current.value = "";
    return () => latch.supersede(scope, attemptId);
  }, [scope, attemptId, latch]);
  if (value === "sent") return null;
  const hasFailed = value === "failed" || value === "mismatched";
  const disabled = props.disabled || value === "sending";

  const send = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    if (disabled) return;
    const claim = latch.claim(scope, attemptId);
    if (claim === undefined) return;
    publish("sending");
    void submit({ attemptId, code: takeWriteOnlyValue(field.current) }).then(
      ({ status }) => {
        if (!claim.isCurrent) return;
        if (status === "submitted") {
          publish("sent");
          return;
        }
        claim.release();
        if (status === "notFound" && props.onNotFound) {
          props.onNotFound();
          return;
        }
        publish(status === "mismatched" ? "mismatched" : "failed");
      },
      () => {
        claim.release();
        // A transport error can quote the request. Keep only the outcome.
        publish("failed");
      },
    );
  };

  return (
    <form className={props.rowClassName ?? "meridian-accounts__resupply"} onSubmit={send}>
      {props.rowClassName && <label htmlFor={fieldId}>{CODE_PROMPT}</label>}
      <input
        id={fieldId}
        ref={field}
        type="password"
        aria-label={props.rowClassName ? undefined : CODE_PROMPT}
        aria-invalid={value === "mismatched"}
        aria-describedby={hasFailed ? failureId : undefined}
        placeholder={props.rowClassName ? undefined : CODE_PROMPT}
        size={CODE_PROMPT.length}
        className="meridian-form__input"
        autoComplete="off"
        spellCheck={false}
        required
        disabled={disabled}
        onChange={() => {
          if (hasFailed) publish("waiting");
        }}
      />
      {hasFailed && (
        <span id={failureId}>
          <InlineRefusal
            code="sign-in-code-failed"
            detail={value === "mismatched" ? props.mismatch : "Couldn't finish sign-in"}
          />
        </span>
      )}
      <button
        type="submit"
        className="meridian-settings-page__action meridian-action-button"
        disabled={disabled}
      >
        Finish sign-in
      </button>
    </form>
  );
}

type Submission = "waiting" | "sending" | "sent" | "failed" | "mismatched";
