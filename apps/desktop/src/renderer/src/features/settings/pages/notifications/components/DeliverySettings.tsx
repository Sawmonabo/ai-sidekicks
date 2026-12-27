import { useCallback, useEffect, useLayoutEffect, useRef } from "react";
import type { AttentionDeliveryListResponse } from "@ai-sidekicks/contracts/attention";
import {
  LoadingNotice,
  LOADING_NOTICE_DELAY_MS,
} from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useIsPastDelay } from "#renderer/hooks/useIsPastDelay.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { NotificationFile } from "./NotificationRow.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

import { EmailDigest } from "./EmailDigest.js";
import { WebAddress } from "./WebAddress.js";

/** Read both delivery channels together on entry, focus, reconnect and a change to attention. */
export function DeliverySettings({
  bridge,
  file,
}: {
  readonly bridge: PlatformBridge;
  readonly file: NotificationFile;
}): React.JSX.Element {
  const clock = useClock();
  const { reading } = useAttention();
  const settings = file.preferences.settings.notifications;
  const { sendTo, mailServer, port, userName } = settings.emailDigest;
  const account = JSON.stringify([sendTo, mailServer, port, userName]);
  const current = useRef(account);
  useLayoutEffect(() => {
    current.current = account;
  }, [account]);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    undefined,
    () =>
      new PushDrivenRead<{ account: typeof account; delivery: AttentionDeliveryListResponse }>({
        clock,
        origin: "notification-delivery",
        read: async (signal) => ({
          account: current.current,
          delivery: unwrapDaemonReply(
            await callDaemon(bridge, "attention.delivery.list", {}, { signal }),
          ),
        }),
        subscribe: () => () => undefined,
        shouldRetryFailedReads: true,
      }),
  );
  const refresh = useCallback(() => {
    read.refresh("user-request");
  }, [read]);
  const projection = reading.phase === "read" ? reading.summary : undefined;
  useEffect(refresh, [refresh, projection, account]);
  const delayed = useIsPastDelay(
    state.kind === "not-loaded" || (state.kind === "loaded" && state.value.account !== account)
      ? clock
      : undefined,
    LOADING_NOTICE_DELAY_MS,
  );
  const value = state.kind === "loaded" ? state.value : undefined;
  const waiting =
    state.kind === "failed" ? (
      <InlineRefusal
        code={state.refusal.code}
        detail="Couldn't load settings"
        isQuiet
        onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
      />
    ) : (
      <LoadingNotice isPastDelay={delayed} placement="inline" title="Loading…" />
    );
  const currentMailbox = value?.account === account;
  return (
    <>
      <WebAddress
        bridge={bridge}
        file={file}
        delivery={value?.delivery.webAddress}
        waiting={value ? undefined : waiting}
        refresh={refresh}
      />
      <EmailDigest
        key={account}
        bridge={bridge}
        file={file}
        delivery={value?.delivery.emailDigest}
        waiting={currentMailbox ? undefined : waiting}
        refresh={refresh}
      />
    </>
  );
}
