// The browser tier: one settings claim a real engine decides and happy-dom cannot. The
// provider-account token field is never React state: it is read from a ref inside the submit
// handler and cleared in the same block. An uncontrolled input's value is the engine's, so
// whether the clear is what a person's browser holds is a question about its editing pipeline,
// which typing here goes through. A unit-tier copy of these cases would pass over the shape
// they refuse.

import { describe, expect, it, vi } from "vitest";
import { act, render } from "@testing-library/react";
import { userEvent } from "vitest/browser";

import { crossMacrotaskBoundary } from "../helpers/macrotask-boundary.js";

import type { ProviderAccountId } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderAccountRegisterResponse } from "@ai-sidekicks/contracts/provider/account/sign-in";

import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { TokenRegistrationForm } from "#renderer/features/settings/pages/providers/components/Token/TokenRegistrationForm.js";
import type { ProviderAccountRegisterCall } from "#renderer/features/settings/pages/providers/sign-in/flow.js";

/** A secret no fixture, scenario, or component copy could produce by accident. */
const TYPED_TOKEN = "zzq-never-echoed-token-8213";

/** The reply a registration gets: the account, and no token member at all. */
const REGISTERED: ProviderAccountRegisterResponse = {
  account: {
    accountId: "pa-0001" as ProviderAccountId,
    provider: "codex",
    displayLabel: "A machine account",
    credentialGeneration: 1,
    billingMode: "metered",
    isDefault: false,
    healthState: "indeterminate",
    healthObservedAt: null,
    observedAuthMode: null,
    loggedInAt: null,
    expectedReloginAtEstimate: null,
    probeEnabled: true,
    lastRefreshObservedAt: null,
    windowStartEnabled: true,
    wakeForWindowStartEnabled: false,
    memoryImport: null,
  },
};

describe("browser — the provider-account token field is write-only in the engine", () => {
  /**
   * The registration form over a register call that answers, mounted as a window mounts it and
   * opened by its `Paste a token instead` press.
   */
  async function renderRegistrationForm(
    register: ProviderAccountRegisterCall,
  ): Promise<HTMLElement> {
    const { container } = render(
      <LiveAnnouncerProvider>
        <TokenRegistrationForm
          register={register}
          provider="codex"
          accounts={[]}
          secretsPlace="keychain"
        />
      </LiveAnnouncerProvider>,
    );
    document.body.append(container);
    const open = [...container.querySelectorAll("button")].find(
      (candidate) => candidate.textContent === "Paste a token instead",
    );
    if (open === undefined) {
      throw new Error("the registration form rendered no Paste a token instead press");
    }
    await act(async () => {
      await userEvent.click(open);
    });
    return container;
  }

  /** The token input, by the label the form gives it rather than by position. */
  function tokenFieldIn(container: HTMLElement): HTMLInputElement {
    const label = [...container.querySelectorAll("label")].find(
      (candidate) => candidate.textContent === "Paste the token you minted at the provider.",
    );
    const field = label === undefined ? null : container.querySelector(`#${label.htmlFor}`);
    if (!(field instanceof HTMLInputElement)) {
      throw new Error("the registration form rendered no token field");
    }
    return field;
  }

  it("sends the masked token once and clears it from the live document", async () => {
    const register = vi.fn<ProviderAccountRegisterCall>().mockResolvedValue(REGISTERED);
    const container = await renderRegistrationForm(register);
    const field = tokenFieldIn(container);
    const label = container.querySelector<HTMLInputElement>('input[type="text"]');
    const submit = container.querySelector<HTMLButtonElement>('button[type="submit"]');
    if (label === null || submit === null) {
      throw new Error("the registration form rendered no name field or no submit");
    }
    expect(field.type).toBe("password");
    expect(field.autocomplete).toBe("off");
    await act(async () => {
      await userEvent.fill(label, REGISTERED.account.displayLabel);
      await userEvent.fill(field, TYPED_TOKEN);
    });
    expect(field.value).toBe(TYPED_TOKEN);

    await act(async () => {
      await userEvent.click(submit);
      await crossMacrotaskBoundary();
    });

    expect(register).toHaveBeenCalledExactlyOnceWith(
      expect.objectContaining({ nonInteractiveToken: TYPED_TOKEN }),
    );
    expect(field.value).toBe("");
    expect(field.getAttribute("value")).toBeNull();
    expect(document.body.innerHTML).not.toContain(TYPED_TOKEN);
    expect(document.body.textContent ?? "").not.toContain(TYPED_TOKEN);
    for (const input of document.body.querySelectorAll<
      HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement
    >("input, textarea, select")) {
      expect(input.value).not.toContain(TYPED_TOKEN);
    }
  });
});
