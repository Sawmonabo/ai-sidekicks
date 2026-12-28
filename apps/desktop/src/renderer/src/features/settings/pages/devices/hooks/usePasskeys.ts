import { useEffect, useRef, useState } from "react";
import type {
  AccountPasskey,
  AccountPasskeyListResponse,
  AccountSelection,
} from "@ai-sidekicks/contracts/account/sign-in";

import { canAddPasskey } from "../controls.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  callDaemon,
  unwrapDaemonReply,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { BrowserSettings } from "#renderer/services/web/account/settings.js";
import { PushDrivenRead, type PushDrivenReadState } from "#renderer/store/reads/push-driven.js";

/** Refresh on entry, focus and reconnect. A confirmation never follows a new head. */
export function usePasskeys(
  account: AccountSelection,
  head: string | null | undefined,
  changed: (() => void) | undefined,
): PasskeyChanges {
  const selected = usePlatformBridge();
  const bridge = selected.desktop?.local ?? selected;
  const clock = useClock();
  const subject = structuralKey([account.expectedRelayOrigin, account.expectedUserId]);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    subject,
    () =>
      new PushDrivenRead<AccountPasskeyListResponse>({
        clock,
        origin: "account-passkeys",
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(await callDaemon(bridge, "account.passkey.list", account, { signal })),
        subscribe: () => () => undefined,
      }),
  );
  const previousHead = useRef(head);
  useEffect(() => {
    if (head !== previousHead.current) {
      previousHead.current = head;
      if (state.kind === "loaded" && state.value.head !== head) read.refresh("user-request");
    }
  }, [head, read, state]);
  const refresh = () => read.refresh("user-request");
  return useChanges(state, refresh, async ({ head, key }) => {
    const reply = await callDaemon(bridge, "account.passkey.remove", {
      account,
      head,
      addition: key.addition,
    });
    // A lost reply can follow a committed removal. Read again, never repeat it.
    refresh();
    changed?.();
    return reply;
  });
}

/** The browser has already verified every passkey addition on its device feed. */
export function useWebPasskeys(settings: BrowserSettings, changed: () => void): PasskeyChanges {
  const value = settings.passkeys();
  return useChanges(
    value ? { kind: "loaded", value } : { kind: "not-loaded" },
    changed,
    async ({ head, key }) => {
      const reply = await settings.reply(() => settings.removePasskey(head, key.addition));
      changed();
      return reply;
    },
    settings,
  );
}

interface PasskeyChanges {
  readonly state: PushDrivenReadState<AccountPasskeyListResponse>;
  readonly selected: Selection | undefined;
  readonly removed: AccountPasskey | undefined;
  readonly pending: boolean;
  readonly canAdd: boolean;
  readonly adding: boolean;
  readonly addRefusal: ExtendedRefusal | undefined;
  readonly refusal: ExtendedRefusal | undefined;
  refresh(): void;
  add(): void;
  ask(key: AccountPasskey): void;
  cancel(): void;
  remove(): void;
}

function useChanges(
  state: PushDrivenReadState<AccountPasskeyListResponse>,
  refresh: () => void,
  remove: (selection: Selection) => Promise<DaemonReply<unknown>>,
  settings?: BrowserSettings,
): PasskeyChanges {
  const [selected, select] = useState<Selection>();
  const [removed, report] = useState<AccountPasskey>();
  const edit = useRowEdit();
  const creation = useRowEdit();
  return {
    state,
    selected,
    removed,
    refresh,
    pending: edit.pending || creation.pending,
    canAdd: settings !== undefined && canAddPasskey(),
    adding: creation.pending,
    addRefusal: creation.refusal,
    add() {
      if (!settings || edit.pending || selected || state.kind !== "loaded") return;
      report(undefined);
      creation.submit(() => settings.reply(() => settings.addPasskey()), refresh);
    },
    refusal: edit.refusal,
    ask(key: AccountPasskey) {
      if (edit.pending || state.kind !== "loaded") return;
      report(undefined);
      edit.clear();
      creation.clear();
      select({ key, head: state.value.head, last: state.value.passkeys.length === 1 });
    },
    cancel() {
      if (edit.pending) return;
      select(undefined);
      edit.clear();
    },
    remove() {
      if (
        selected === undefined ||
        edit.refusal !== undefined ||
        state.kind !== "loaded" ||
        selected.head !== state.value.head
      )
        return;
      edit.submit(
        () => remove(selected),
        () => {
          select(undefined);
          report(selected.key);
        },
      );
    },
  };
}

interface Selection {
  readonly key: AccountPasskey;
  readonly head: AccountPasskeyListResponse["head"];
  readonly last: boolean;
}
