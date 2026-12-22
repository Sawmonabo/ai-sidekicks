// The refusal is never suppressed, and the handoff never becomes an act.

import {
  PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE,
  PROVIDER_ACCOUNT_NOT_REGISTERED_CODE,
} from "@ai-sidekicks/contracts/provider/account/methods";
import type {
  ProviderAccountId,
  ProviderCredentialRemedy,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { cleanup, render } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { refuse } from "#renderer/lib/refusal/contract.js";
import { ACCOUNT_PLANE_REMEDY_SENTENCES } from "#renderer/lib/provider-accounts/sentences.js";
import { ServedProviderSections } from "#renderer/store/providers/ServedProviderSections.test-support.js";
import { withAnnouncer } from "#test/helpers/app/frame-fixtures.js";
import { liveRegionText } from "#test/helpers/live-region.js";
import { AccountPlaneRefusal } from "./AccountPlaneRefusal.js";

const DAEMON_SENTENCE = "The daemon's own sentence, unchanged.";

afterEach(() => {
  cleanup();
});

function renderRefusal(
  code: string,
  carriedRemedy?: ProviderCredentialRemedy,
): {
  /** The refusal as drawn, apart from the announcer's regions. */
  readonly shown: HTMLElement;
  /** What the announcer's assertive lane says. */
  readonly announced: () => string;
  /** The navigation the handoff's button calls. */
  readonly openPage: ReturnType<typeof vi.fn>;
} {
  const openPage = vi.fn();
  const { container } = render(
    <div className="account-plane-refusal-under-test">
      <AccountPlaneRefusal
        refusal={refuse("provider-account", code, DAEMON_SENTENCE)}
        provider={"claude" as ProviderId}
        carriedRemedy={carriedRemedy}
        openPage={openPage}
      />
    </div>,
    { wrapper: withAnnouncer(ServedProviderSections) },
  );
  const shown = container.querySelector<HTMLElement>(".account-plane-refusal-under-test");
  if (shown === null) {
    throw new Error("the refusal was not drawn");
  }
  return { shown, announced: () => liveRegionText(container, "assertive"), openPage };
}

describe("an account-plane refusal on a console screen", () => {
  it("draws the code's words before what it adds, and reads both out in that order", () => {
    const { shown, announced } = renderRefusal(PROVIDER_ACCOUNT_NOT_REGISTERED_CODE);
    const words = "Provider account not registered";
    const remedy = "No accounts for Claude Code";
    const text = shown.textContent;
    expect(text.indexOf(words)).toBe(0);
    expect(text.indexOf(words)).toBeLessThan(text.indexOf(remedy));
    expect(text).not.toContain(DAEMON_SENTENCE);
    // The remedy is read out as drawn, after the reason; the button beside it is not.
    const drawnRemedy = shown.querySelector(".meridian-account-handoff__sentence")?.textContent;
    expect(drawnRemedy).toContain(remedy);
    expect(announced()).toBe(`${words} ${drawnRemedy ?? ""}`);
  });

  it("offers one navigation, and moving is all pressing it does", () => {
    const { shown, openPage } = renderRefusal(PROVIDER_ACCOUNT_NOT_REGISTERED_CODE);
    const actions = shown.querySelectorAll<HTMLButtonElement>(".meridian-account-handoff__action");
    expect(actions).toHaveLength(1);
    actions[0]?.click();
    expect(openPage.mock.calls).toStrictEqual([["providers"]]);
  });

  it("offers a refused account move the remedy that account carries, and none without it", () => {
    const tokenAccount = renderRefusal(PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE, {
      kind: "pasteToken",
      accountId: "pa-0001" as ProviderAccountId,
    });
    const tokenText = tokenAccount.shown.textContent;
    expect(tokenText).toContain("Login expired");
    expect(tokenAccount.shown.querySelector(".meridian-account-handoff__action")).not.toBeNull();
    expect(tokenText).not.toContain(ACCOUNT_PLANE_REMEDY_SENTENCES.signIn());
    cleanup();
    const uncarried = renderRefusal(PROVIDER_ACCOUNT_NOT_AUTHENTICATED_CODE);
    expect(uncarried.shown.querySelector(".meridian-account-handoff")).toBeNull();
    expect(uncarried.announced()).toBe("Login expired");
  });
});
