import { useContext, useEffect, useRef, useState } from "react";
import { releasesChord } from "#shared/chord.js";
import {
  listedAccount,
  type ListedProviderAccount,
} from "#renderer/lib/provider-accounts/listing.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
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
  const settled = useRef(Promise.resolve());
  const [mark, setMark] = useState<AccountMark>();
  useEffect(() => () => gesture.current?.cancel(), [owner, frameStore, route]);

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

    // A second quick tap starts from the default committed by the first.
    settled.current = settled.current.then(async () => {
      if (signal.aborted) return;
      const reply = await callDaemon(bridge, "provider.account.list", {}, { signal });
      if (signal.aborted) return;
      frameStore.reportAct("load accounts", reply.status === "refused" ? reply.refusal : undefined);
      if (reply.status === "refused") {
        current.cancel();
        return;
      }
      current.accounts = reply.value.accounts.flatMap((account) =>
        account.provider === provider ? (listedAccount(account, section) ?? []) : [],
      );
      if (!current.accounts.length) {
        current.cancel();
        frameStore.showToast({ title: "No accounts", ink: "settled", leaving: { kind: "fade" } });
        return;
      }
      if (gesture.current === current) setMark(choice(current));
      await released;
      if (signal.aborted) return;
      const selection = choice(current);
      const account = selection?.accounts[selection.index];
      if (!account) return;
      const result = await callDaemon(bridge, "provider.account.current.update", {
        accountId: account.accountId,
      });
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
