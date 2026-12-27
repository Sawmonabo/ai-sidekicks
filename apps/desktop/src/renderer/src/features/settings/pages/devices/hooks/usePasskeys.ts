import { useEffect, useRef, useState } from "react";
import type {
  AccountPasskey,
  AccountPasskeyListResponse,
  AccountSelection,
} from "@ai-sidekicks/contracts/account/sign-in";

import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Refresh on entry, focus and reconnect. A confirmation never follows a new head. */
export function usePasskeys(
  account: AccountSelection,
  head: string | null | undefined,
  changed: (() => void) | undefined,
) {
  const bridge = usePlatformBridge();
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
  const [selected, select] = useState<Selection>();
  const [removed, report] = useState<AccountPasskey>();
  const edit = useRowEdit();
  const refresh = (): void => read.refresh("user-request");
  return {
    state,
    selected,
    removed,
    refresh,
    pending: edit.pending,
    refusal: edit.refusal,
    ask(key: AccountPasskey) {
      if (edit.pending || state.kind !== "loaded") return;
      report(undefined);
      edit.clear();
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
        async () => {
          const reply = await callDaemon(bridge, "account.passkey.remove", {
            account,
            head: selected.head,
            addition: selected.key.addition,
          });
          // A lost reply can follow a committed removal. Read again, never repeat it.
          refresh();
          changed?.();
          return reply;
        },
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
