import { useContext, useEffect, useRef, useState } from "react";
import { releasesChord } from "#shared/chord.js";
import type { ListedProviderAccount } from "#renderer/lib/provider-accounts/listing.js";
import { listedAccounts } from "#renderer/store/provider-accounts/fold.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { readLeadProviderId } from "#renderer/services/daemon/session/event/agents.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import type { AccountMark } from "../AccountCycle.js";

/** Count presses while the registry loads. Only release can submit a choice, including a quick tap. */
export function useAccountCycle(
  context: Pick<ScreenContext, "bridge" | "frameStore" | "sessionStoreRegistry" | "route">,
  owner: Window,
): AccountCycleControls {
  const { frameStore, bridge, sessionStoreRegistry, route } = context;
  const providers = useContext(ProviderSectionsContext)?.state;
  const gesture = useRef<Gesture | undefined>(undefined);
  const clock = useBridgeClock();
  const [mark, setMark] = useState<AccountMark>();
  useEffect(() => () => gesture.current?.cancel(), [owner, frameStore, route, bridge]);

  function press(event: KeyboardEvent): boolean {
    if (gesture.current) {
      gesture.current.steps += 1;
      setMark(choice(gesture.current));
      return true;
    }
    if (event.repeat || frameStore.getState().isModalDialogOpen || providers?.status !== "served") {
      return false;
    }
    const session =
      route.kind === "session" ? sessionStoreRegistry.peek(route.sessionId) : undefined;
    const provider = session
      ? readLeadProviderId(selectStandingEvents(session.snapshot()))
      : route.kind === "settings" && route.page === "providers"
        ? owner.document.activeElement?.closest("[data-provider]")?.getAttribute("data-provider")
        : undefined;
    const section = providers.sections.find((entry) => entry.provider === provider);
    if (!section) return false;
    const controller = new AbortController();
    const { signal } = controller;
    const current: Gesture = { steps: 1, cancel: () => controller.abort() };
    gesture.current = current;
    const released = new Promise<void>((resolve) => {
      function detach(): void {
        owner.removeEventListener("keyup", release, true);
        owner.removeEventListener("blur", current.cancel);
        signal.removeEventListener("abort", detach);
        gesture.current = undefined;
        setMark(undefined);
        resolve();
      }
      function release(up: KeyboardEvent): void {
        if (releasesChord(event, up)) detach();
      }
      owner.addEventListener("keyup", release, true);
      owner.addEventListener("blur", current.cancel);
      signal.addEventListener("abort", detach);
    });

    const registry = createProviderAccountRead(bridge, clock);
    void registry
      .chooseCurrent(signal, async (reply) => {
        frameStore.reportAct(
          "load accounts",
          reply.status === "refused" ? reply.refusal : undefined,
        );
        if (reply.status === "refused") {
          current.cancel();
          return;
        }
        current.accounts = listedAccounts(reply.value.accounts, [section]);
        if (!current.accounts.some((account) => account.isDefault)) {
          current.cancel();
          frameStore.showToast({
            title: current.accounts.length ? "Couldn’t switch accounts" : "No accounts",
            ink: "settled",
            leaving: { kind: "fade" },
          });
          return;
        }
        if (gesture.current === current) setMark(choice(current));
        await released;
        const selection = choice(current);
        return selection?.accounts[selection.index]?.accountId;
      })
      .then((result) => {
        if (!result) return;
        frameStore.reportAct(
          "switch accounts",
          result.status === "refused" ? result.refusal : undefined,
          undefined,
          section.provider,
        );
      });
    return true;
  }

  return { mark, press };
}

interface AccountCycleControls {
  readonly mark: AccountMark | undefined;
  readonly press: (event: KeyboardEvent) => boolean;
}

interface Gesture {
  steps: number;
  accounts?: readonly ListedProviderAccount[];
  readonly cancel: () => void;
}

function choice(gesture: Gesture): AccountMark | undefined {
  const { accounts, steps } = gesture;
  if (!accounts?.length) return undefined;
  const index = (accounts.findIndex((account) => account.isDefault) + steps) % accounts.length;
  return { accounts, index };
}
