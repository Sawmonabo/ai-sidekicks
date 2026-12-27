import { useState } from "react";
import type {
  AccountSignInAttemptId,
  AccountSignInCodeSubmitRequest,
  AccountSignInCodeSubmitResponse,
  AccountSignInState,
} from "@ai-sidekicks/contracts/account/sign-in";
import { useOpenSignInPage } from "#renderer/features/settings/hooks/useOpenSignInPage.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** The sign-in block leaves the page as soon as the account is signed in. */
export type AccountSignInReading = Exclude<AccountSignInState, { state: "signedIn" }>;

/** Keep the proposed relay here until success. Only the initiating window opens a browser. */
export function useAccountSignIn(
  bridge: PlatformBridge,
  state: AccountSignInReading,
): Operation & {
  readonly browser: ReturnType<typeof useOpenSignInPage>;
  readonly address: string;
  changeAddress(next: string): void;
  setPasting(pasting: boolean): void;
  act(link?: string): Promise<void>;
  submit(request: AccountSignInCodeSubmitRequest): Promise<AccountSignInCodeSubmitResponse>;
} {
  const [address, setAddress] = useState("");
  const [startedHere, setStartedHere] = useState<AccountSignInAttemptId>();
  const latch = useGenerationLatch();
  const key = state.state === "signedOut" ? state.state : state.attemptId;
  const { value, publish } = useSubjectScopedState<Operation>(bridge, key, () => ({}));
  const browser = useOpenSignInPage(
    state.state === "signingIn" && state.step === "inBrowser"
      ? {
          attemptId: state.attemptId,
          address: { accountSignInAttemptId: state.attemptId },
          openAutomatically: startedHere === state.attemptId,
        }
      : undefined,
  );

  async function act(link?: string): Promise<void> {
    const claim = latch.claim(bridge, key);
    if (claim === undefined) return;
    publish({ isPending: true, pasting: link !== undefined });
    if (state.state !== "signedOut") {
      const reply = await callDaemon(bridge, "account.signInAttempt.cancel", {
        attemptId: state.attemptId,
      });
      publish(reply.status === "refused" ? { refusal: reply.refusal } : {});
    } else if (link !== undefined) {
      const reply = await callDaemon(bridge, "account.signIn.link", { link: link.trim() });
      publish(reply.status === "refused" ? { pasting: true, refusal: reply.refusal } : {});
    } else {
      const reply = await callDaemon(bridge, "account.signIn", {
        startedFrom: "app",
        way: "browser",
        ...(state.relayOrigin === null ? { relayAddress: address.trim() } : {}),
      });
      // The stream covers failures too and can deliver before the start reply.
      if (reply.status === "served" && reply.value.status === "started") {
        setStartedHere(reply.value.attemptId);
      }
      publish(reply.status === "refused" ? { refusal: reply.refusal } : {});
    }
    claim.release();
  }

  return {
    ...value,
    browser,
    address,
    changeAddress(next: string) {
      setAddress(next);
      publish({});
    },
    setPasting(pasting) {
      publish({ pasting });
    },
    act,
    async submit({ attemptId, code }: AccountSignInCodeSubmitRequest) {
      return unwrapDaemonReply(
        await callDaemon(bridge, "account.signInCode.submit", { attemptId, code: code.trim() }),
      );
    },
  };
}

interface Operation {
  readonly pasting?: boolean;
  readonly isPending?: boolean;
  readonly refusal?: Refusal;
}
