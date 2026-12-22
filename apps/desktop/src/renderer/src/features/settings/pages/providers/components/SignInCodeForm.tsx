import { useRef, type FormEvent, type ReactNode } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import type { ProviderSignInCodeRequest } from "#renderer/services/provider-accounts/deliveries.js";
import type { ProviderSignInCodeCall } from "../sign-in/flow.js";

const CODE_PROMPT = "Paste the code the sign-in page shows";
/** Answer only the current prompt. A repeated prompt, even on the same attempt, starts empty. */
export function SignInCodeForm(props: {
  readonly prompt: ProviderSignInCodeRequest;
  readonly submit: ProviderSignInCodeCall;
}): ReactNode {
  const { prompt, submit } = props;
  const field = useRef<HTMLInputElement>(null);
  const latch = useGenerationLatch();
  const { value, publish } = useSubjectScopedState<Submission>(prompt, "code", () => "waiting");
  if (value === "sent") return null;

  const send = (event: FormEvent<HTMLFormElement>): void => {
    event.preventDefault();
    const claim = latch.claim(prompt, "code");
    if (claim === undefined) return;
    publish("sending");
    void submit({ attemptId: prompt.attemptId, code: takeWriteOnlyValue(field.current) }).then(
      ({ status }) => {
        if (status === "mismatched") claim.release();
        publish(status === "mismatched" ? "mismatched" : "sent");
      },
      () => {
        claim.release();
        // A transport error can quote the request. Keep only the outcome.
        publish("failed");
      },
    );
  };

  return (
    <form className="meridian-accounts__resupply" onSubmit={send}>
      <input
        ref={field}
        type="password"
        aria-label={CODE_PROMPT}
        placeholder={CODE_PROMPT}
        size={CODE_PROMPT.length}
        className="meridian-form__input"
        autoComplete="off"
        spellCheck={false}
        required
        disabled={value === "sending"}
      />
      <button
        type="submit"
        className="meridian-settings-page__action meridian-action-button"
        disabled={value === "sending"}
      >
        Finish sign-in
      </button>
      {value === "failed" || value === "mismatched" ? (
        <InlineRefusal
          code="sign-in-code-failed"
          detail={
            value === "mismatched"
              ? "Couldn't finish sign-in · Code belongs to another sign-in"
              : "Couldn't finish sign-in"
          }
        />
      ) : null}
    </form>
  );
}

type Submission = "waiting" | "sending" | "sent" | "failed" | "mismatched";
