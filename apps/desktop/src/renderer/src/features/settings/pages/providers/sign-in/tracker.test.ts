import { describe, expect, it, vi } from "vitest";

import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";

import { RefusalError, refuse } from "#renderer/lib/refusal/contract.js";

import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import {
  accountPlaneCalls,
  PROVIDER_SIGN_IN_ATTEMPT,
  type AccountPlaneCalls,
} from "../account-plane-bridge.test-support.js";
import type { ProviderSignInCompletion } from "#renderer/services/provider-accounts/deliveries.js";
import { startProviderSignIn } from "./flow.js";
import { ProviderSignInFlowTracker, runningSignInKey } from "./tracker.js";

const RUNNING_ACCOUNT_ID = "pa-0001" as ProviderAccountId;
const WAITING_ACCOUNT_ID = "pa-0002" as ProviderAccountId;

/**
 * A tracker over stub calls, bound the way the page binds it. The real
 * `startProviderSignIn` is used so a case drives the outcome narrowing it performs too.
 */
function trackerOver(
  calls: AccountPlaneCalls,
  onFlowSettled: () => void = (): void => undefined,
): ProviderSignInFlowTracker {
  return new ProviderSignInFlowTracker({
    startProviderSignIn: async (accountId) => await startProviderSignIn(calls.signIn, accountId),
    cancelProviderSignIn: async (attempt) => {
      await calls.cancelSignIn({ attemptId: attempt.attemptId });
    },
    onFlowSettled,
  });
}

/** The registry's report that one attempt is over, with how it ended. */
function completionOf(
  attemptId: string,
  outcome: ProviderSignInCompletion["outcome"],
  failureReason?: string,
): ProviderSignInCompletion {
  return {
    kind: "signInCompleted",
    attemptId,
    accountId: RUNNING_ACCOUNT_ID,
    outcome,
    ...(failureReason === undefined ? {} : { failureReason }),
  };
}

/** A tracker whose start is served and whose cancel is honored. */
function trackerOverServedCalls(): {
  readonly tracker: ProviderSignInFlowTracker;
  readonly calls: AccountPlaneCalls;
  readonly onFlowSettled: ReturnType<typeof vi.fn>;
} {
  const onFlowSettled = vi.fn();
  const calls = accountPlaneCalls({
    signIn: PROVIDER_SIGN_IN_ATTEMPT,
    cancel: { status: "canceled" },
  });
  return { tracker: trackerOver(calls, onFlowSettled), calls, onFlowSettled };
}

describe("ProviderSignInFlowTracker", () => {
  it("takes the latest start even when its predecessor has yet to answer", async () => {
    const { tracker, calls } = trackerOverServedCalls();
    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    tracker.start({ accountId: WAITING_ACCOUNT_ID });
    expect(calls.signIn).toHaveBeenCalledTimes(2);
    await crossMacrotaskBoundary();
    expect(tracker.snapshot().flow).toEqual({
      kind: "live",
      target: { accountId: WAITING_ACCOUNT_ID },
      attempt: PROVIDER_SIGN_IN_ATTEMPT,
    });
    expect(tracker.snapshot().refusalByTarget.size).toBe(0);
  });

  it("offers the tracker again once the running flow has been canceled", async () => {
    const { tracker, onFlowSettled } = trackerOverServedCalls();

    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    tracker.cancel();
    await crossMacrotaskBoundary();

    expect(tracker.snapshot().flow.kind).toBe("idle");
    expect(onFlowSettled).toHaveBeenCalledTimes(1);
    expect(runningSignInKey(tracker.snapshot())).toBeUndefined();

    // Negative control for the guard: a single-flight key never released would make every later
    // start unreachable.
    tracker.start({ accountId: WAITING_ACCOUNT_ID });
    expect(tracker.snapshot().flow).toEqual({
      kind: "starting",
      target: { accountId: WAITING_ACCOUNT_ID },
    });
    expect(tracker.snapshot().refusalByTarget.has(WAITING_ACCOUNT_ID)).toBe(false);
  });

  it("accepts a late success after reconnect even while a restart is canceling", async () => {
    const { tracker, calls, onFlowSettled } = trackerOverServedCalls();

    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    tracker.noteSubscriptionReopened();
    expect(tracker.snapshot().flow).toMatchObject({ kind: "live", recovery: "reopened" });
    expect(onFlowSettled).not.toHaveBeenCalled();
    tracker.signInAgain();
    tracker.noteSignInCompleted(completionOf(PROVIDER_SIGN_IN_ATTEMPT.attemptId, "succeeded"));
    await crossMacrotaskBoundary();

    expect(calls.cancelSignIn).toHaveBeenCalledTimes(1);
    expect(calls.signIn).toHaveBeenCalledTimes(1);
    expect(tracker.snapshot().flow.kind).toBe("idle");
    expect(onFlowSettled).toHaveBeenCalledTimes(1);
    tracker.start({ accountId: WAITING_ACCOUNT_ID });
    expect(tracker.snapshot().flow).toEqual({
      kind: "starting",
      target: { accountId: WAITING_ACCOUNT_ID },
    });
  });

  // Negative control: the correlation is on the attempt id, so another window's completion must
  // not take this card down; otherwise a tracker ending on any completion would pass.
  it("leaves the flow alone for a completion naming another attempt", async () => {
    const { tracker, onFlowSettled } = trackerOverServedCalls();

    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    tracker.noteSignInCompleted(completionOf("some-other-attempt", "failed", "Code expired"));

    expect(tracker.snapshot().flow.kind).toBe("live");
    expect(onFlowSettled).not.toHaveBeenCalled();
  });

  it("ends a failed flow whose completion arrived before the start reply recorded it", async () => {
    // The tail opens before `provider.account.signIn` is called, so a flow that finishes fast
    // reports its completion while the start reply is still traveling; the tracker would
    // otherwise record an attempt that is already over and hold the key until cancel. A failed
    // attempt stays on screen as not finished, with the provider's own reason.
    const { tracker, onFlowSettled } = trackerOverServedCalls();

    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    tracker.noteSignInCompleted(
      completionOf(PROVIDER_SIGN_IN_ATTEMPT.attemptId, "failed", "Code expired"),
    );
    tracker.noteSignInCompleted(completionOf("another-attempt", "succeeded"));
    await crossMacrotaskBoundary();

    expect(tracker.snapshot().flow).toEqual({
      kind: "unfinished",
      target: { accountId: RUNNING_ACCOUNT_ID },
      failureReason: "Code expired",
    });
    expect(onFlowSettled).toHaveBeenCalledTimes(1);
    expect(runningSignInKey(tracker.snapshot())).toBeUndefined();
  });

  it("reads a start the provider refused as unfinished, any other on its row", async () => {
    const calls = accountPlaneCalls({});
    const tracker = trackerOver(calls);
    const refusedWith = (code: string, providerFailureDetail?: string): void => {
      const refusal = {
        ...refuse("daemon", code, "The service's own sentence."),
        providerFailureDetail,
      };
      calls.signIn.mockRejectedValueOnce(new RefusalError(refusal));
    };

    refusedWith("provider.unavailable");
    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    expect(tracker.snapshot().flow).toEqual({
      kind: "unfinished",
      target: { accountId: RUNNING_ACCOUNT_ID },
      failureReason: undefined,
    });
    expect(tracker.snapshot().refusalByTarget.size).toBe(0);

    const reason = "The provider refused the device code.";
    refusedWith("provider.account.notAuthenticated", reason);
    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    expect(tracker.snapshot().flow).toMatchObject({ kind: "unfinished", failureReason: reason });

    // Negative control: a refusal of the start itself stays on the account's row.
    refusedWith("provider.account.signInUnsupported");
    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    await crossMacrotaskBoundary();
    expect(tracker.snapshot().flow.kind).toBe("idle");
    expect(tracker.snapshot().refusalByTarget.get(RUNNING_ACCOUNT_ID)?.code).toBe(
      "provider.account.signInUnsupported",
    );
  });

  it("installs nothing once disposed", async () => {
    const { tracker } = trackerOverServedCalls();

    tracker.start({ accountId: RUNNING_ACCOUNT_ID });
    tracker.dispose();
    await crossMacrotaskBoundary();

    expect(tracker.snapshot().flow).toEqual({
      kind: "starting",
      target: { accountId: RUNNING_ACCOUNT_ID },
    });
    tracker.start({ accountId: WAITING_ACCOUNT_ID });
    expect(tracker.snapshot().refusalByTarget.size).toBe(0);
  });
});
