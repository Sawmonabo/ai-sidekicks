import type { AccountSignInState } from "@ai-sidekicks/contracts/account/sign-in";
import type { DeviceListReading } from "@ai-sidekicks/contracts/device";
import type { FrameReply } from "../latest-frame.js";
import { useEffect, useRef, useSyncExternalStore } from "react";
import { useSharedFeedState } from "#renderer/store/hooks/useSharedFeedState.js";
import { useMachineSettingsStore } from "../../machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { usePlatformBridge } from "../../platform/hooks/usePlatformBridge.js";
import { deviceAccountFor } from "../devices.js";

/** The signed-in screen and any active attribution share one account observation per bridge. */
export function useDeviceAccount(bridge: PlatformBridge): {
  readonly reply: FrameReply<AccountSignInState> | undefined;
  readonly retry: (() => void) | undefined;
} {
  const account = deviceAccountFor(bridge);
  const state = useSharedFeedState(account, undefined);
  const reply = state?.reply;
  return {
    reply,
    retry:
      reply?.status === "refused" && reply.retryStanding === "spent"
        ? () => account.reread()
        : undefined,
  };
}

/** Only the Devices page requests a reading when Remote Control is off. */
export function useDeviceList(remoteControl: boolean | undefined): {
  readonly reply: FrameReply<DeviceListReading> | undefined;
  readonly retry: () => void;
} {
  const bridge = usePlatformBridge();
  const devices = useSharedFeedState(
    deviceAccountFor(bridge),
    undefined,
    (state) => state?.devices,
  );
  const reply = useSharedFeedState(devices, undefined);
  const previous = useRef(remoteControl);
  useEffect(() => {
    if (
      previous.current !== undefined &&
      remoteControl !== undefined &&
      previous.current !== remoteControl
    )
      devices?.reread();
    previous.current = remoteControl;
  }, [remoteControl, devices]);
  return { reply, retry: bridge.web?.account.retry ?? (() => devices?.reread()) };
}

/** A local-only session never dials the account in order to label a row. */
export function useDeviceName(deviceId: string | undefined): string | undefined {
  const bridge = usePlatformBridge();
  const settings = useMachineSettingsStore(bridge.desktop?.local ?? bridge, false);
  const readEnabled = () =>
    bridge.web !== undefined || settings.value?.snapshot().reading?.settings.remoteControl === true;
  const enabled = useSyncExternalStore(settings.subscribe, readEnabled, readEnabled);
  const account = enabled && deviceId !== undefined ? deviceAccountFor(bridge) : undefined;
  const devices = useSharedFeedState(account, undefined, (state) => state?.devices);
  return useSharedFeedState(devices, undefined, (reply) => {
    if (!reply || reply.status !== "served" || reply.value.type === "unread") return undefined;
    const { machines, devices: linked } = reply.value.list;
    return (
      machines.find((machine) => machine.machineId === deviceId)?.name ??
      linked.find((device) => device.deviceId === deviceId)?.name
    );
  });
}
