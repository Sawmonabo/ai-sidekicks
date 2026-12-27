import { Suspense, type ReactNode } from "react";
import type { AccountSelection } from "@ai-sidekicks/contracts/account/sign-in";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { MachineSettingSwitchRow } from "../../components/MachineSettingSwitchRow.js";
import { PreferenceToggleRow } from "../../components/PreferenceToggleRow.js";
import { Rename } from "../../components/Rename.js";
import { SignInAddress } from "../../components/SignInAddress.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import { DEVICES_CONTROLS, deviceAwakeControl } from "./controls.js";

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
import { Passkeys } from "./Passkeys.js";

/** Devices follows this computer's account only while the background service answers. */
export function Body({ mainProcessState, bridge }: SettingsPageContext): ReactNode {
  return mainProcessState.connection.kind === "connected" ? (
    <Account bridge={bridge} mainProcessState={mainProcessState} />
  ) : null;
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
                here={mainProcessState.deviceId}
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
  account,
}: Pick<SettingsPageContext, "bridge"> & {
  readonly here: string | undefined;
  readonly account: AccountSelection;
}): ReactNode {
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const Devices = findSettingsPageBody("devices");
  if (Devices === undefined) return <Passkeys account={account} />;
  const awake = deviceAwakeControl(bridge.app.hostWords);
  const { remote, link, ports } = DEVICES_CONTROLS;
  return (
    <Suspense fallback={<LoadingNotice clock={clock} title="Loading…" />}>
      <Devices
        here={here}
        remoteControl={preferences.snapshot.reading?.settings.remoteControl}
        link={link}
        ports={ports}
        Rename={Rename}
        Address={SignInAddress}
        anchor={(id) => settingsControlAnchor({ id, label: id }, "self")}
        renderPasskeys={(head, changed) => (
          <Passkeys account={account} head={head} changed={changed} />
        )}
        localControls={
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
        }
        renderRemoteOff={(id, pending, turnOff) => (
          <PreferenceToggleRow
            control={{ ...remote, id: `${remote.id}-${id}` }}
            checked
            checkedByDefault={false}
            isPending={pending}
            descriptionLines={[remote.hint]}
            onCheckedChange={(enabled) => {
              if (!enabled) turnOff();
            }}
          />
        )}
      />
    </Suspense>
  );
}
