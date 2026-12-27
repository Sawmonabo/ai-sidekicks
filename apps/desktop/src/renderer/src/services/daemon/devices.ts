import type { AccountSignInState } from "@ai-sidekicks/contracts/account/sign-in";
import type { DeviceListReading } from "@ai-sidekicks/contracts/device";
import { ACCOUNT_SIGN_IN_STREAM, CONTROL_PLANE_STREAM } from "#shared/daemon/streams.js";
import { RealClock } from "#renderer/lib/clock.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { machineSettingsHolder } from "../machine-settings/holder.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { openLatestFrame } from "./latest-frame.js";
import type { ControlPlaneResult } from "#shared/daemon/method-bindings.js";
import type { WebAccount } from "../web/account.js";
import type { Selection } from "../web/account/settings.js";
import { callDaemon, type DaemonReply } from "./reply.js";

/** Signed-in authority chosen by the host. A browser never acts through a computer. */
export type DeviceSource = PlatformBridge | WebAccount;

/** The Devices page and attribution follow the same account. SharedFeed forgets its
 * reading on last release. A different sign-in or transport gets a fresh list. */
export function deviceAccountFor(bridge: PlatformBridge): ReturnType<typeof accountFeed> {
  return accounts.feedFor(bridge.desktop?.local ?? bridge);
}
const accounts = new BridgeFeeds(accountFeed);

/** Desktop delegates to its service. The browser only uses its own signed account. */
export function callDevice<M extends Selection["procedure"]>(
  source: DeviceSource,
  request: Selection & { readonly procedure: M },
): Promise<DaemonReply<ControlPlaneResult<M>>> {
  if ("daemon" in source) {
    if (!source.web)
      return callDaemon<M>(source.desktop?.local ?? source, "controlPlane.call", request);
    source = source.web.account;
  }
  const { settings } = source;
  return settings.reply(() => settings.call<M>(request));
}

type Account = DaemonReply<AccountSignInState>;
type Devices = DaemonReply<DeviceListReading>;

interface AccountState {
  readonly reply: Account;
  readonly connection: symbol;
  readonly devices: ReturnType<typeof deviceFeed> | undefined;
}

function accountFeed(bridge: PlatformBridge) {
  const clock = new RealClock();
  return new SharedFeed<Account, AccountState | undefined>(
    (publish) => {
      const account = bridge.web?.account;
      if (!account) return openLatestFrame(bridge, clock, ACCOUNT_SIGN_IN_STREAM, {}, publish);
      const update = () => {
        const { userId, displayName } = account.snapshot().account;
        publish({
          status: "served",
          value: { state: "signedIn", userId, displayName, relayOrigin: account.issuer },
        });
      };
      update();
      return account.subscribe(update);
    },
    {
      initial: undefined,
      open: () => (previous, reply) => {
        const connection = bridge.transportReconnect.connection;
        const before = previous?.reply.status === "served" ? previous.reply.value : undefined;
        const state = reply.status === "served" ? reply.value : undefined;
        let devices: AccountState["devices"];
        if (state?.state === "signedIn" && state.relayOrigin !== null) {
          const same =
            previous !== undefined &&
            (bridge.web !== undefined || previous.connection === connection) &&
            before?.state === "signedIn" &&
            before.relayOrigin === state.relayOrigin &&
            before.userId === state.userId;
          devices = same ? previous.devices : deviceFeed(bridge, clock, connection);
        }
        return { reply, connection, devices };
      },
    },
  );
}

function deviceFeed(bridge: PlatformBridge, clock: RealClock, connection: symbol) {
  const feed = new SharedFeed<Devices, Devices | undefined>(
    (publish) => {
      const account = bridge.web?.account;
      if (account) {
        const update = () => publish({ status: "served", value: account.reading() });
        update();
        return account.subscribe(update);
      }
      const enabled = (): boolean | undefined =>
        machineSettingsHolder.valueIfCurrent(bridge)?.snapshot().reading?.settings.remoteControl;
      return openLatestFrame(
        bridge,
        clock,
        CONTROL_PLANE_STREAM,
        { procedure: "device.subscribe", input: {} },
        (reply) => {
          if (connection === bridge.transportReconnect.connection) publish(reply);
        },
        (frame) =>
          // A disabled machine must not reopen a closed feed for a passive name lookup.
          enabled() === false ||
          connection !== bridge.transportReconnect.connection ||
          (frame.type === "held" && frame.reason === "notFollowing") ||
          (frame.type === "unread" && (!enabled() || frame.reason === "signedOut")),
      );
    },
    { initial: undefined, open: () => (_old, frame) => frame },
  );
  return feed;
}
