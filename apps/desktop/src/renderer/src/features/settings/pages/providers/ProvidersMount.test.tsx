// The Providers page over a scenario's bridge: its registry read and its sign-in start reaching
// the scenario's scripted replies through `callDaemon`, and the registry's tail reaching the page;
// and the account list's own words while it is read and after a refused read.

import { MACHINE_SETTINGS_DEFAULTS } from "@ai-sidekicks/contracts/machine/settings";
import type { DistroName } from "@ai-sidekicks/contracts/place";
import type { ProviderInstallUpdateProgress } from "@ai-sidekicks/contracts/provider/install";
import type {
  ProviderPlaceRequest,
  ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
import { cleanup, fireEvent, render, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { RETRY_WAITS_MS } from "#renderer/lib/reads/refresh/retries.js";
import {
  createFixtureBridge,
  type FixtureBridge,
} from "#renderer/services/platform/bridge.fixture.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSection } from "#renderer/store/providers/sections.test-support.js";
import { withDaemonCall, withDaemonSubscribe } from "#test/helpers/fixture/bridge.js";
import { FixtureBridgeProvider } from "#test/helpers/app/frame-fixtures.js";
import { settleScheduledRead } from "#test/helpers/scheduled-read.js";
import { drawnText, liveRegionText } from "#test/helpers/live-region.js";
import { settle } from "#test/helpers/settle.js";
import { CONCURRENT_STREAMING_SCENARIO } from "#fixtures/scenarios/concurrent-streaming.js";
import { pressFirstStartControl, signInAddressOf } from "./ProvidersPage.test-support.js";
import { ProvidersMount } from "./ProvidersMount.js";

afterEach(() => {
  cleanup();
});

/** The settings feed is healthy while these cases exercise provider failures. */
function providersFixture(): FixtureBridge {
  const fixture = createFixtureBridge({ scenario: CONCURRENT_STREAMING_SCENARIO });
  const reading = { settings: MACHINE_SETTINGS_DEFAULTS };
  return {
    ...fixture,
    bridge: {
      ...fixture.bridge,
      machineSettings: {
        ...fixture.bridge.machineSettings,
        read: async () => reading,
        subscribe: (deliver) => {
          deliver(reading);
          return () => undefined;
        },
      },
    },
  };
}

/** The Providers page over `fixture`, before its first registry read lands. */
function renderProvidersPage(fixture: FixtureBridge): HTMLElement {
  const { container } = render(
    <FixtureBridgeProvider fixture={fixture}>
      <LiveAnnouncerProvider>
        <ProvidersMount />
      </LiveAnnouncerProvider>
    </FixtureBridgeProvider>,
  );
  return container;
}

/** The Providers page over the concurrent-streaming fixture, its first registry read landed. */
async function mountProvidersPage(): Promise<{
  readonly container: HTMLElement;
  readonly fixture: FixtureBridge;
}> {
  const fixture = providersFixture();
  const container = renderProvidersPage(fixture);
  await settleScheduledRead(fixture.scenarioEngine.clock);
  return { container, fixture };
}

/** The connection stays closed for the opening registry read and its automatic retries. */
function fixtureRefusingRegistryReads(): FixtureBridge {
  const fixture = providersFixture();
  const { daemon } = fixture.bridge;
  let refusals = 0;
  return {
    ...fixture,
    bridge: {
      ...fixture.bridge,
      daemon: {
        ...daemon,
        call: (method, params) => {
          if (method === "provider.account.list" && refusals < RETRY_WAITS_MS.length) {
            refusals += 1;
            return Promise.reject(new Error("the connection closed"));
          }
          return daemon.call(method, params);
        },
      },
    },
  };
}

describe("ProvidersMount", () => {
  it("draws no reading line for a read inside the short delay, and its own words after a refusal", async () => {
    const fixture = fixtureRefusingRegistryReads();
    const container = renderProvidersPage(fixture);
    // The read is in flight, but its line waits out the short delay; the refusal lands inside it.
    expect(container.textContent).not.toContain("Loading…");

    await settleScheduledRead(fixture.scenarioEngine.clock);
    expect(container.textContent).toContain("Couldn't load accounts");
    // The words are the page's, never the refusal's code or detail.
    expect(container.textContent).not.toContain("call-rejected");
    expect(container.textContent).not.toContain("not answering");

    for (const wait of RETRY_WAITS_MS.slice(1)) {
      expect(within(container).queryByRole("button", { name: "Try again" })).toBeNull();
      await settle(() => {
        fixture.scenarioEngine.advance(wait);
      });
      await settleScheduledRead(fixture.scenarioEngine.clock);
    }
    fireEvent.click(screenButton(container, "Try again"));
    await settleScheduledRead(fixture.scenarioEngine.clock);
    expect(container.textContent).toContain("sam@example.com · Max");
  });

  it("keeps an update on its Windows command when the Windows app has no accounts", async () => {
    const fixture = providersFixture();
    const place = {
      installation: {
        state: "installed",
        canUpdate: true,
        rawVersion: "1.0",
        latestVersion: "1.1",
      },
      commandPath: null,
      checkedAt: "2026-01-01T07:00:00.000Z",
    } as const;
    const section: ProviderSection = {
      ...providerSection("claude", "Claude Code"),
      places: [
        { ...place, place: "windows" },
        { ...place, place: { distro: "Ubuntu" as DistroName }, isChecking: true },
      ],
    };
    const { provider } = section;
    const { bridge, calls } = withDaemonCall(fixture.bridge, async ({ method }, pass) => {
      if (method === "provider.installUpdate.start") return {};
      if (method === "provider.probe") return { settings: section };
      if (method !== "provider.account.list") return pass();
      return {
        accounts: [],
        usageWindows: [],
        readiness: [{ provider, state: "noAccount", remedy: { kind: "register", provider } }],
      };
    });
    let update: ((frame: ProviderInstallUpdateProgress) => void) | undefined;
    let disconnect: (() => void) | undefined;
    const subscribed = withDaemonSubscribe(bridge, (pass, deliver, request, end, event) => {
      if (
        event !== "provider.installUpdate.subscribe" ||
        (request as ProviderPlaceRequest).place !== "windows"
      )
        return pass();
      update = deliver;
      disconnect = () => end?.({ reason: "failed", message: "Service restarted" });
      return () => {
        update = undefined;
        disconnect = undefined;
      };
    });
    const windows = {
      ...subscribed,
      app: {
        ...subscribed.app,
        platform: "win32" as const,
        hostWords: {
          device: "computer",
          reveal: "Show in File Explorer",
          wslSignIn: "Windows and the Linux app in WSL have separate sign-ins.",
        },
      },
    };
    const copy = vi.spyOn(windows.native, "copyToClipboard");
    const { container } = render(
      <FixtureBridgeProvider fixture={{ ...fixture, bridge: windows }}>
        <ProviderSectionsContext.Provider
          value={{
            state: { status: "served", sections: [section] },
            readAgain: () => () => undefined,
          }}
        >
          <LiveAnnouncerProvider>
            <ProvidersMount />
          </LiveAnnouncerProvider>
        </ProviderSectionsContext.Provider>
      </FixtureBridgeProvider>,
    );
    await settleScheduledRead(fixture.scenarioEngine.clock);
    expect(drawnText(container)).toContain("No accounts for Claude Code");
    expect(drawnText(container)).toContain("Linux app in WSL");
    expect(drawnText(container)).not.toContain("Not signed in");
    const native = within(container).getByRole("group", { name: "Windows" });
    const distribution = within(container).getByRole("group", { name: "Ubuntu (WSL)" });
    expect(screenButton(distribution, "Checking…").disabled).toBe(true);
    expect(screenButton(native, "Check again").disabled).toBe(false);
    const failure: ProviderInstallUpdateProgress = {
      provider,
      state: "notUpdated",
      reason: "Access denied",
      version: "1.0",
      command: "claude update",
    };
    await settle(() => update?.(failure));
    expect(native.textContent).toContain("Access denied");
    expect(liveRegionText(container, "assertive")).not.toContain("Access denied");
    fireEvent.click(screenButton(native, "Update"));
    await settle();
    expect(calls).toContainEqual({
      method: "provider.installUpdate.start",
      params: { provider, place: "windows" },
    });
    expect(screenButton(native, "Updating…").disabled).toBe(true);
    expect(screenButton(distribution, "Update").disabled).toBe(false);
    expect(native.textContent).not.toContain("Access denied");
    await settle(() => update?.({ ...failure }));
    expect(liveRegionText(container, "assertive")).toContain(
      "Claude Code did not update: Access denied",
    );
    expect(native.textContent).toContain("Update available · 1.1");
    expect(distribution.textContent).not.toContain("Access denied");
    fireEvent.click(screenButton(native, "Copy command"));
    await settle();
    expect(copy).toHaveBeenCalledWith({ text: failure.command });

    // The job was running when the service restarted. The new stream has nothing to replay.
    fireEvent.click(screenButton(native, "Update"));
    await settle(() => update?.({ provider, state: "running" }));
    expect(screenButton(native, "Check again").disabled).toBe(true);
    await settle(disconnect);
    expect(screenButton(native, "Update").disabled).toBe(false);
    expect(native.textContent).toContain("Couldn't confirm whether Claude Code updated");
    fireEvent.click(screenButton(native, "Check again"));
    await settle();
    expect(native.textContent).not.toContain("Couldn't confirm");
  });

  it("draws the scenario's scripted registry and starts a sign-in through it", async () => {
    const { container, fixture } = await mountProvidersPage();
    const accountRows = container.querySelectorAll(".meridian-accounts__rows > li");
    expect([...accountRows].map((row) => row.textContent)).toStrictEqual([
      expect.stringContaining("sam@example.com · Max"),
      expect.stringContaining("Personal · Claude Code token"),
      expect.stringContaining("sam@example.org · Business · Example Inc"),
    ]);

    pressFirstStartControl(container);
    // The scripted sign-in answers after its latency.
    await settle(() => {
      fixture.scenarioEngine.advance(200);
    });
    expect(signInAddressOf(container)).toContain("provider.example.test/device");
    // The code arrived 200 ms into the second. The first clock tick after a full second
    // has elapsed comes 1,800 ms later. Subsequent ticks each advance one second.
    expect(container.textContent).toContain("Code expires in 15:00");
    await settle(() => {
      fixture.scenarioEngine.advance(1800);
    });
    expect(container.textContent).toContain("Code expires in 14:59");
    await settle(() => {
      fixture.scenarioEngine.advance(1000);
    });
    expect(container.textContent).toContain("Code expires in 14:58");
  });

  it("says a failed sign-in did not finish, then clears one that finishes", async () => {
    const { container, fixture } = await mountProvidersPage();
    const signInEndsAfterStart = async (): Promise<void> => {
      pressFirstStartControl(container);
      await settle(() => {
        fixture.scenarioEngine.advance(200);
      });
      expect(signInAddressOf(container)).toContain("provider.example.test/device");
      // The scripted sign-in ends on its own seconds later, reported on the registry's tail.
      await settle(() => {
        fixture.scenarioEngine.advance(5000);
      });
      expect(signInAddressOf(container)).toBeUndefined();
    };

    // The first sign-in fails, with the provider's own reason under the line.
    await signInEndsAfterStart();
    expect(drawnText(container)).toContain("Sign-in did not finish");
    expect(drawnText(container)).toContain("The device code expired before it was entered.");
    expect(liveRegionText(container, "assertive")).toBe(
      "Sign-in did not finish The device code expired before it was entered.",
    );

    // `Sign in` is still there, and the next attempt finishes and leaves nothing drawn.
    await signInEndsAfterStart();
    expect(drawnText(container)).not.toContain("Sign-in did not finish");
  });

  it("reports no completion for a sign-in canceled before it finishes", async () => {
    const { container, fixture } = await mountProvidersPage();
    const registryFrames: unknown[] = [];
    fixture.bridge.daemon.subscribe("provider.account.subscribe", {}, (frame) => {
      registryFrames.push(frame);
    });
    pressFirstStartControl(container);
    await settle(() => {
      fixture.scenarioEngine.advance(200);
    });
    const [cancelControl] = [
      ...container.querySelectorAll(".meridian-accounts__signin button"),
    ].filter((button) => button.textContent === "Cancel");
    if (cancelControl === undefined) {
      throw new Error("the running sign-in rendered no control to cancel it");
    }
    fireEvent.click(cancelControl);
    await settle(() => undefined);

    // Past the moment the scripted sign-in would have finished on its own.
    await settle(() => {
      fixture.scenarioEngine.advance(5000);
    });
    expect(registryFrames).toStrictEqual([]);
  });

  it("says the provider did not accept a pasted token, the field left empty", async () => {
    const { container, fixture } = await mountProvidersPage();
    const form = container.querySelector<HTMLFormElement>(".meridian-accounts__resupply");
    const field = form?.querySelector<HTMLInputElement>('input[type="password"]');
    if (form === null || field === undefined || field === null) {
      throw new Error("the expired token account drew no field to paste a fresh token into");
    }
    fireEvent.change(field, { target: { value: "a-token-the-provider-refuses" } });
    fireEvent.submit(form);
    await settle(() => {
      fixture.scenarioEngine.advance(200);
    });

    expect(form.querySelector(".meridian-settings-page__state--failed")?.textContent).toBe(
      "Couldn't register · Token not accepted",
    );
    expect(liveRegionText(container, "assertive")).toBe("Couldn't register · Token not accepted");
    expect(field.value).toBe("");
    expect(form.querySelector<HTMLButtonElement>('button[type="submit"]')?.disabled).toBe(false);
  });

  it("moves the default to a signed-in account and refuses one whose login is gone", async () => {
    const { container, fixture } = await mountProvidersPage();
    const pressAccountRow = async (label: string): Promise<void> => {
      const row = [...container.querySelectorAll(".meridian-accounts__rows > li")].find(
        (candidate) => candidate.textContent.includes(label),
      );
      const press = row?.querySelector("button");
      if (press === undefined || press === null) {
        throw new Error(`the account list drew no row to press for ${label}`);
      }
      fireEvent.click(press);
      await settle(() => {
        fixture.scenarioEngine.advance(200);
      });
      await settleScheduledRead(fixture.scenarioEngine.clock);
    };

    // The signed-in account takes the mark, which the re-read registry shows.
    await pressAccountRow("sam@example.com · Max");
    const workRow = [...container.querySelectorAll(".meridian-accounts__rows > li")].find((row) =>
      row.textContent.includes("sam@example.com · Max"),
    );
    expect(workRow?.textContent).toContain("Default");

    // The token account's login is gone, so the move is refused with its own way back, the
    // remedy the refusal carried rather than one guessed from the code.
    await pressAccountRow("Personal · Claude Code token");
    expect(container.querySelector(".meridian-refusal__message")?.textContent).toBe(
      "Login expired",
    );
    expect(container.querySelector(".meridian-accounts__resupply")).not.toBeNull();
  });
});

/** The page's button reading `name`. */
function screenButton(container: HTMLElement, name: string): HTMLButtonElement {
  const button = [...container.querySelectorAll("button")].find(
    (candidate) => candidate.textContent === name,
  );
  if (button === undefined) {
    throw new Error(`no button reads ${name}`);
  }
  return button;
}
