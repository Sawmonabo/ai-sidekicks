import { useCallback, useEffect } from "react";
import type { AttentionDeliveryListResponse } from "@ai-sidekicks/contracts/attention";
import {
  LoadingNotice,
  LOADING_NOTICE_DELAY_MS,
} from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useIsPastDelay } from "#renderer/hooks/useIsPastDelay.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { NotificationFile } from "./NotificationRow.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

import { keychainWords, MAILBOX_CHANGED } from "../outcome.js";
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
  const current = useLatestRef({ account, expected: settings.emailDigest });
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    undefined,
    () =>
      new PushDrivenRead<{ account: typeof account; delivery: AttentionDeliveryListResponse }>({
        clock,
        origin: "notification-delivery",
        read: async (signal) => ({
          account: current.current.account,
          delivery: unwrapDaemonReply(
            await callDaemon(
              bridge,
              "attention.delivery.list",
              { expected: current.current.expected },
              { signal },
            ),
          ),
        }),
        subscribe: () => () => undefined,
        shouldRetryFailedReads: true,
        isPartlyFailed: ({ delivery }) =>
          delivery.webAddress.address.state === "unavailable" ||
          delivery.emailDigest.credentials.state !== "read",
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
  const address = value?.delivery.webAddress.address;
  const credentials =
    value?.account === account ? value.delivery.emailDigest.credentials : undefined;
  const retry = state.kind === "loaded" && state.retryStanding === "spent" ? refresh : undefined;
  const unavailable = (cause: string) => (
    <InlineRefusal
      code="attention.delivery.storeUnavailable"
      detail={keychainWords(cause)}
      isQuiet
      onTryAgain={retry}
    />
  );
  const mailWaiting =
    credentials === undefined ? (
      waiting
    ) : credentials.state === "read" ? undefined : credentials.state === "unavailable" ? (
      unavailable(credentials.cause)
    ) : (
      <InlineRefusal
        code="attention.delivery.notConfigured"
        isQuiet
        detail={credentials.state === "mailboxChanged" ? MAILBOX_CHANGED : "Couldn't load settings"}
        onTryAgain={retry}
      />
    );
  return (
    <>
      <WebAddress
        bridge={bridge}
        file={file}
        delivery={value?.delivery.webAddress}
        waiting={
          address === undefined
            ? waiting
            : address.state === "unavailable"
              ? unavailable(address.cause)
              : undefined
        }
        refresh={refresh}
      />
      <EmailDigest
        key={account}
        bridge={bridge}
        file={file}
        delivery={value?.delivery.emailDigest}
        waiting={mailWaiting}
        refresh={refresh}
      />
    </>
  );
}
