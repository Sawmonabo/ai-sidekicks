// The Providers page, driven over a registry reading built from the contract types.
// Every state asserted is one the wire can carry, and the sign-in cases drive the real tracker
// through plain stub calls.

import type {
  ProviderAccountId,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";
import { act, cleanup, fireEvent, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { Emitter } from "#renderer/lib/emitter.js";
import type {
  ProviderSignInCodeRequest,
  ProviderSignInCompletion,
} from "#renderer/services/provider-accounts/deliveries.js";
import { crossMacrotaskBoundary } from "#test/helpers/macrotask-boundary.js";
import {
  ACCOUNT_REGISTRY,
  mountAccountsPage,
  pressFirstStartControl,
  signInAddressOf,
  startControls,
  WIRE_LIMIT_IDS,
} from "./ProvidersPage.test-support.js";
import {
  accountPlaneCalls,
  PROVIDER_SIGN_IN_ATTEMPT,
} from "./account-plane-bridge.test-support.js";
import type { ReadAccountList } from "./account-readout.js";
import type { ProviderSignInCodeCall } from "./sign-in/flow.js";

afterEach(() => {
  cleanup();
});

describe("ProvidersPage", () => {
  it("keeps quota readings with their account and marks a superseded credential", () => {
    const { container } = mountAccountsPage({ registry: ACCOUNT_REGISTRY });
    const work = screen.getByRole("table", { name: /sam/u });
    const batch = screen.getByRole("table", { name: /batch/u });
    const priorCredential = "From before this account’s credential changed";

    expect(within(work).getByText("Weekly, Opus")).not.toBeNull();
    expect(within(work).queryByText(priorCredential)).toBeNull();

    fireEvent.click(screen.getByRole("button", { name: /batch/u }));
    expect(within(batch).getByText("Weekly, all models")).not.toBeNull();
    expect(within(batch).queryByText("Weekly, Opus")).toBeNull();
    expect(within(batch).getByText(priorCredential)).not.toBeNull();
    for (const limitId of WIRE_LIMIT_IDS) {
      expect(container.textContent).not.toContain(limitId);
    }
  });

  it("disables only the control that started the current sign-in", async () => {
    const signIns = new Emitter<ProviderSignInCodeRequest | ProviderSignInCompletion>("sign-in");
    const submitSignInCode = vi
      .fn<ProviderSignInCodeCall>()
      .mockResolvedValueOnce({ status: "submitted" })
      .mockResolvedValueOnce({ status: "notFound" });
    const { container } = mountAccountsPage({
      registry: { ...ACCOUNT_REGISTRY, signIns },
      operations: { ...accountPlaneCalls({ signIn: PROVIDER_SIGN_IN_ATTEMPT }), submitSignInCode },
    });
    expect(startControls(container).some((control) => !control.disabled)).toBe(true);
    await act(async () => {
      pressFirstStartControl(container);
      await crossMacrotaskBoundary();
    });

    // The flow the press started is on screen, with its code and its way out...
    expect(signInAddressOf(container)).toContain("provider.example.test/device");
    expect(screen.getAllByRole("button", { name: "Cancel" })).toHaveLength(1);
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Signing in…" }).disabled).toBe(
      true,
    );
    expect(startControls(container).some((control) => !control.disabled)).toBe(true);
    expect(container.textContent).not.toContain("already running");

    const prompt = "Paste the code the sign-in page shows";
    const { attemptId } = PROVIDER_SIGN_IN_ATTEMPT;
    act(() => signIns.emit({ kind: "signInCodeRequested", attemptId: "another-attempt" }));
    expect(screen.queryByLabelText(prompt)).toBeNull();
    act(() => signIns.emit({ kind: "signInCodeRequested", attemptId }));
    const input = screen.getByLabelText<HTMLInputElement>(prompt);
    fireEvent.change(input, { target: { value: "pasted-code" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Finish sign-in" }));
      await crossMacrotaskBoundary();
    });
    expect(submitSignInCode).toHaveBeenCalledWith({ attemptId, code: "pasted-code" });
    expect(input.value).toBe("");
    expect(screen.queryByLabelText(prompt)).toBeNull();

    // The service may stop waiting between a fresh prompt and the person's reply.
    act(() => signIns.emit({ kind: "signInCodeRequested", attemptId }));
    fireEvent.change(screen.getByLabelText(prompt), { target: { value: "another-code" } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Finish sign-in" }));
      await crossMacrotaskBoundary();
    });
    expect(screen.queryByLabelText(prompt)).toBeNull();
    expect(screen.getByText("Code wasn't sent")).not.toBeNull();
    expect(screen.getByRole<HTMLButtonElement>("button", { name: "Sign in again" }).disabled).toBe(
      false,
    );
  });

  // An expired code is a dead end unless the card offers the way back: ending the old flow and
  // starting the same account's sign-in again, in that order, since the daemon holds one flow.
  it("says an expired code expired and signs the same account in again on Sign in again", async () => {
    const operations = accountPlaneCalls({
      signIn: { ...PROVIDER_SIGN_IN_ATTEMPT, expiresAt: "2000-01-01T00:00:00.000Z" },
      cancel: { status: "canceled" },
    });
    const { container } = mountAccountsPage({ registry: ACCOUNT_REGISTRY, operations });
    const account = ACCOUNT_REGISTRY.accounts.find((entry) => entry.healthState === "homeMissing");
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Sign in" }));
      await crossMacrotaskBoundary();
    });
    expect(container.textContent).toContain("Code expired · Sign in again");

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Sign in again" }));
      await crossMacrotaskBoundary();
    });

    expect(operations.cancelSignIn).toHaveBeenCalledWith({
      attemptId: PROVIDER_SIGN_IN_ATTEMPT.attemptId,
    });
    // Both starts renew the same registered account.
    const [firstStart, secondStart] = operations.signIn.mock.calls.map(([request]) => request);
    expect(operations.signIn).toHaveBeenCalledTimes(2);
    expect(firstStart).toStrictEqual({ accountId: account?.accountId });
    expect(secondStart).toStrictEqual(firstStart);
  });
});

/**
 * The registry with its Claude default read as a token account whose login expired. Cast: the
 * generated readiness type carries its remedy's schema reference, which no literal satisfies.
 */
const EXPIRED_TOKEN_REGISTRY: ReadAccountList = {
  ...ACCOUNT_REGISTRY,
  readiness: ACCOUNT_REGISTRY.readiness.map((entry) =>
    entry.provider === "claude"
      ? ({
          provider: entry.provider,
          state: "reauthRequired",
          resolvedAccountId: "pa-0001" as ProviderAccountId,
          remedy: { kind: "pasteToken", accountId: "pa-0001" as ProviderAccountId },
        } as ProviderReadiness)
      : entry,
  ),
};

describe("ProvidersPage — a fresh token for an expired token account", () => {
  // A fresh token pasted without the account it belongs to would register a second account and
  // leave the expired one, with its spend and history, behind.
  it("replaces the token on the account the remedy names and clears the field", async () => {
    const register = accountPlaneCalls({
      register: { account: ACCOUNT_REGISTRY.accounts[0] as ReadAccountList["accounts"][0] },
    }).register;
    const { container } = mountAccountsPage({
      registry: EXPIRED_TOKEN_REGISTRY,
      operations: { register },
    });
    const field = screen.getByLabelText<HTMLInputElement>(
      "Paste the token you minted at the provider",
    );
    fireEvent.change(field, { target: { value: "fresh-token" } });
    await act(async () => {
      fireEvent.submit(field.form as HTMLFormElement);
      await crossMacrotaskBoundary();
    });

    expect(register.mock.calls).toStrictEqual([
      [
        {
          provider: "claude",
          billingMode: "subscription",
          accountId: "pa-0001",
          nonInteractiveToken: "fresh-token",
        },
      ],
    ]);
    expect(field.value).toBe("");
    expect(container.textContent).toContain("Token saved · in the keychain");
  });
});
