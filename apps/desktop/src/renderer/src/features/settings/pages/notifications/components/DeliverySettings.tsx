import { useCallback, useEffect, useLayoutEffect, useMemo, useRef } from "react";
import type { AttentionDeliveryListResponse } from "@ai-sidekicks/contracts/attention";
import {
  LoadingNotice,
  LOADING_NOTICE_DELAY_MS,
} from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useIsPastDelay } from "#renderer/hooks/useIsPastDelay.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { refusalWords } from "../outcome.js";
import { EmailDigest } from "./EmailDigest.js";
import { WebAddress } from "./WebAddress.js";

/** Read both delivery channels together on entry, focus, reconnect and a change to attention. */
export function DeliverySettings({
  bridge,
  preferences,
}: {
  readonly bridge: PlatformBridge;
  readonly preferences: MachineSettingsBinding;
}): React.JSX.Element {
  const clock = useClock();
  const { reading } = useAttention();
  const settings = preferences.settings.notifications;
  const { sendTo, mailServer, port, userName } = settings.emailDigest;
  const account = useMemo(
    () => ({ sendTo, mailServer, port, userName }),
    [sendTo, mailServer, port, userName],
  );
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
    state.kind === "not-loaded" ? clock : undefined,
    LOADING_NOTICE_DELAY_MS,
  );
  if (state.kind === "not-loaded") {
    return <LoadingNotice isPastDelay={delayed} placement="inline" title="Loading…" />;
  }
  if (state.kind === "failed") {
    return (
      <InlineRefusal
        code={state.refusal.code}
        detail={refusalWords(state.refusal)}
        onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
      />
    );
  }
  const disabled = preferences.isPending("notifications");
  return (
    <>
      <WebAddress
        bridge={bridge}
        settings={settings.webAddress}
        delivery={state.value.delivery.webAddress}
        disabled={disabled}
        choose={(webAddress) => preferences.choose("notifications", { ...settings, webAddress })}
        refresh={refresh}
      />
      <EmailDigest
        bridge={bridge}
        settings={settings.emailDigest}
        delivery={state.value.delivery.emailDigest}
        disabled={disabled || account !== state.value.account}
        choose={(emailDigest) => preferences.choose("notifications", { ...settings, emailDigest })}
        refresh={refresh}
      />
    </>
  );
}
