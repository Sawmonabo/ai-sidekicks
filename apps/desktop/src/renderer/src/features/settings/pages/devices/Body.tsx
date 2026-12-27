import { Suspense, type ReactNode } from "react";
import type { AccountSelection } from "@ai-sidekicks/contracts/account/sign-in";
import type { MachineEntry } from "@ai-sidekicks/contracts/device";
import {
  useLinkedMachineSettings,
  useMachineSettings,
} from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { linkedSettingsTarget } from "#renderer/services/machine-settings/holder.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { LinkedSettingsTarget } from "#renderer/services/platform/bridge.js";
import { MachineSettingSwitchRow } from "../../components/MachineSettingSwitchRow.js";
import { PreferenceToggleRow } from "../../components/PreferenceToggleRow.js";
import { Rename } from "../../components/Rename.js";
import { SignInAddress, BrowserAddress } from "../../components/SignInAddress.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import {
  DEVICES_CONTROLS,
  deviceAwakeControl,
  linkedAwakeControl,
  remoteOffControl,
} from "./controls.js";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { useDeviceAccount } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SettingsPageContext } from "../../types.js";
import { findSettingsPageBody } from "../body-registry.js";
import { AccountSignIn } from "./AccountSignIn.js";
import type { WebAccount } from "#renderer/services/web/account.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { DevicesPageProps } from "#renderer/registries/devices.js";
import { Passkeys, WebPasskeys } from "./Passkeys.js";

/** Account administration stays on the receiving device across a target disconnect. */
export function Body({ mainProcessState, bridge }: SettingsPageContext): ReactNode {
  return bridge.web || bridge.desktop || mainProcessState.connection.kind === "connected" ? (
    <Account bridge={bridge} mainProcessState={mainProcessState} />
  ) : null;
}

/** The same account actions remain available when all computers are turned off. */
export function AccountDevices({
  account,
  clock,
  locale,
  settingsTarget,
}: {
  readonly account: WebAccount;
  readonly clock: Clock;
  readonly locale: string;
  readonly settingsTarget: LinkedSettingsTarget;
}): ReactNode {
  const profile = account.snapshot().account;
  return (
    <StandingContent>
      <div className="meridian-settings-page">
        <p className="meridian-settings-page__state">
          Signed in as <WireFigure value={profile.displayName} />
        </p>
        <Directory
          source={account}
          clock={clock}
          locale={locale}
          standalone
          here={undefined}
          remoteControl={undefined}
          localControls={null}
          settingsTarget={settingsTarget}
        />
      </div>
    </StandingContent>
  );
}

function Account({
  bridge,
  mainProcessState,
}: Pick<SettingsPageContext, "bridge" | "mainProcessState">): ReactNode {
  const clock = useClock();
  const { reply, retry } = useDeviceAccount(bridge);
  if (reply === undefined) return <LoadingNotice clock={clock} title="Loading…" />;
  if (reply.status === "refused") {
    return (
      <InlineRefusal
        code={reply.refusal.code}
        detail="Couldn't load the account"
        onTryAgain={retry}
        isQuiet
      />
    );
  }
  const state = reply.value;

  return (
    <StandingContent>
      <div className="meridian-settings-page">
        {state.state === "signedIn" ? (
          <>
            <AnnouncedLine
              element="p"
              className="meridian-settings-page__state"
              words={`Signed in as ${formatWireString(state.displayName)}`}
              politeness="polite"
            >
              Signed in as <WireFigure value={state.displayName} />
            </AnnouncedLine>
            {state.relayOrigin !== null && (
              <SignedIn
                bridge={bridge}
                here={
                  bridge.web?.machine.machineId ??
                  (bridge.desktop
                    ? bridge.desktop.directory.snapshot().localId
                    : mainProcessState.deviceId)
                }
                browserConnection={
                  bridge.web !== undefined &&
                  mainProcessState.remote?.machineId === bridge.web.machine.machineId
                    ? mainProcessState.remote.state
                    : undefined
                }
                key={structuralKey([state.relayOrigin, state.userId])}
                account={{ expectedRelayOrigin: state.relayOrigin, expectedUserId: state.userId }}
              />
            )}
          </>
        ) : (
          <AccountSignIn bridge={bridge} state={state} />
        )}
      </div>
    </StandingContent>
  );
}

function SignedIn({
  bridge,
  here,
  browserConnection,
  account,
}: Pick<SettingsPageContext, "bridge"> & {
  readonly here: string | undefined;
  readonly browserConnection: DevicesPageProps["browserConnection"];
  readonly account: AccountSelection;
}): ReactNode {
  const selected = usePlatformBridge();
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const locale = useClockLocale();
  const awake = deviceAwakeControl(bridge);
  const { remote } = DEVICES_CONTROLS;
  return (
    <Directory
      source={bridge.web?.account ?? bridge}
      selection={account}
      clock={clock}
      locale={locale}
      here={here}
      browserConnection={browserConnection}
      settingsTarget={linkedSettingsTarget(selected)}
      remoteControl={bridge.web ? undefined : preferences.snapshot.reading?.settings.remoteControl}
      localControls={
        !bridge.web && (
          <>
            <MachineSettingSwitchRow
              member="remoteControl"
              control={remote}
              preferences={preferences}
              isPastLoadingDelay={isPastLoadingDelay}
              descriptionLines={[remote.hint]}
            />
            <MachineSettingSwitchRow
              member="keepAwakeForOtherDevices"
              control={awake}
              preferences={preferences}
              isPastLoadingDelay={isPastLoadingDelay}
              descriptionLines={[awake.hint]}
            />
          </>
        )
      }
    />
  );
}

function LinkedAwake({
  machine,
  clock,
  settingsTarget,
}: {
  readonly machine: MachineEntry;
  readonly clock: Clock;
  readonly settingsTarget: LinkedSettingsTarget;
}): ReactNode {
  const control = linkedAwakeControl(machine);
  const { preferences, connected } = useLinkedMachineSettings(() =>
    machine.remoteControl ? settingsTarget(machine.machineId) : undefined,
  );
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  return (
    <MachineSettingSwitchRow
      member="keepAwakeForOtherDevices"
      control={control}
      preferences={preferences}
      isPastLoadingDelay={connected && isPastLoadingDelay}
      descriptionLines={[control.hint]}
    />
  );
}

function Directory({
  selection,
  settingsTarget,
  ...props
}: Pick<
  DevicesPageProps,
  | "source"
  | "clock"
  | "locale"
  | "here"
  | "remoteControl"
  | "localControls"
  | "standalone"
  | "browserConnection"
> & {
  readonly selection?: AccountSelection;
  readonly settingsTarget: LinkedSettingsTarget;
}): ReactNode {
  const { source, clock, locale } = props;
  const account = "daemon" in source ? undefined : source;
  const Devices = findSettingsPageBody("devices");
  if (!Devices) {
    if (account)
      return (
        <WebPasskeys
          settings={account.settings}
          clock={clock}
          locale={locale}
          changed={account.retry}
        />
      );
    return selection ? <Passkeys account={selection} /> : null;
  }
  const { link, ports } = DEVICES_CONTROLS;
  return (
    <Suspense fallback={<LoadingNotice clock={clock} title="Loading…" />}>
      <Devices
        {...props}
        Rename={Rename}
        link={link}
        ports={ports}
        Address={props.standalone ? BrowserAddress : SignInAddress}
        anchor={(id) => settingsControlAnchor({ id, label: id }, "self")}
        renderLinkedAwake={(machine) => (
          <LinkedAwake machine={machine} clock={clock} settingsTarget={settingsTarget} />
        )}
        renderPasskeys={(head, changed) =>
          account ? (
            <WebPasskeys
              settings={account.settings}
              clock={clock}
              locale={locale}
              changed={changed}
            />
          ) : selection ? (
            <Passkeys account={selection} head={head} changed={changed} />
          ) : null
        }
        renderRemoteOff={(id, pending, turnOff) => {
          const control = remoteOffControl(account, id);
          return (
            <PreferenceToggleRow
              control={control}
              checked
              checkedByDefault={false}
              isPending={pending}
              descriptionLines={[control.hint]}
              onCheckedChange={(enabled) => {
                if (!enabled) turnOff();
              }}
            />
          );
        }}
      />
    </Suspense>
  );
}
