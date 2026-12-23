import { useEffect, useRef } from "react";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { ExternalTarget } from "#shared/preload-api.js";

/** Open a sign-in once in its initiating window and again on an explicit press. */
export function useOpenSignInPage(
  attempt:
    | {
        readonly attemptId: string;
        readonly address: ExternalTarget;
        readonly openAutomatically: boolean;
      }
    | undefined,
): {
  readonly refusal: Refusal | undefined;
  readonly isOpening: boolean;
  readonly hasOpened: boolean;
  readonly openSignInPage: () => void;
} {
  const bridge = usePlatformBridge();
  const { value, publish } = useSubjectScopedState<"waiting" | "opening" | "opened" | "failed">(
    bridge,
    attempt?.attemptId,
    () => "waiting",
  );
  const opened = useRef<string | undefined>(undefined);
  const openSignInPage = (): void => {
    if (attempt === undefined || value === "opening") return;
    opened.current = attempt.attemptId;
    publish("opening");
    // The bridge error can include the sign-in URL.
    void bridge.native.openExternal(attempt.address).then(
      () => publish("opened"),
      () => publish("failed"),
    );
  };
  useEffect(() => {
    if (attempt?.openAutomatically === true && opened.current !== attempt.attemptId) {
      openSignInPage();
    }
  }, [attempt?.attemptId, attempt?.openAutomatically]);
  return {
    refusal: value === "failed" ? SIGN_IN_PAGE_UNOPENED : undefined,
    isOpening: value === "opening",
    hasOpened: value === "opened",
    openSignInPage,
  };
}

const SIGN_IN_PAGE_UNOPENED = refuse(
  "sign-in-page",
  "open-sign-in-page-failed",
  "Couldn't open the browser",
);
