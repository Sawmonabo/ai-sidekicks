import { useEffect, useState, useSyncExternalStore } from "react";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { MachineSwitch } from "#renderer/components/MachineSwitch/MachineSwitch.js";
import { WorkingIndicator } from "#renderer/components/WorkingIndicator/WorkingIndicator.js";
import { WebDevices } from "#renderer/features/settings/index.js";
import { OpenWindowFrames } from "#renderer/lib/open-window-frames.js";
import type { WebAccount } from "#renderer/services/web/account.js";
import {
  WebHost,
  BROWSER_WINDOW_ID,
  type MachineSelection,
} from "#renderer/services/web/bridge.js";
import { canOfferHomeScreen } from "#renderer/services/web/bridge/host.js";
import { AppProviders } from "../AppProviders.js";
import "./WebConsole.css";

/** This tab is the console window. A new machine gets its own frame, stores and guarded routes. */
export function WebConsole({ account }: { readonly account: WebAccount }): React.JSX.Element {
  const [chosen, hold] = useState<ChosenConsole>();
  useEffect(() => {
    const host = new WebHost(account, (selection) => hold({ host, selection }));
    return host.close;
  }, [account]);
  const [frames] = useState(() => new OpenWindowFrames());
  const [offer, dismiss] = useState(() => account.justLinked && canOfferHomeScreen());
  if (!chosen)
    return (
      <div className="meridian-web-start" role="status">
        <WorkingIndicator /> Opening your console…
      </div>
    );
  const { host, selection } = chosen;
  return (
    <>
      {selection.bridge ? (
        <AppProviders
          key={selection.machineId}
          bridge={selection.bridge}
          frames={frames}
          openWindow={(id) => (id === BROWSER_WINDOW_ID ? window : null)}
        />
      ) : (
        <MachineRequired account={account} host={host} selection={selection} />
      )}
      {selection.addressIssue ? (
        <div className="meridian-web-install" role="status">
          {selection.addressIssue.retry ? (
            <>
              Couldn't check the session address.{" "}
              <TryAgainButton onPress={selection.addressIssue.retry} />
            </>
          ) : (
            "That session is not here."
          )}{" "}
          <button type="button" className="meridian-clickable-word" onClick={host.dismissAddress}>
            Dismiss
          </button>
        </div>
      ) : offer ? (
        <div className="meridian-web-install" role="status">
          For notifications, tap Share, then Add to Home Screen.{" "}
          <button type="button" className="meridian-clickable-word" onClick={() => dismiss(false)}>
            Dismiss
          </button>
        </div>
      ) : null}
    </>
  );
}

interface ChosenConsole {
  readonly host: WebHost;
  readonly selection: MachineSelection;
}

function MachineRequired({
  account,
  host,
  selection,
}: ChosenConsole & { readonly account: WebAccount }): React.JSX.Element {
  const { machines } = useSyncExternalStore(account.subscribe, account.snapshot);
  const current = machines.find((entry) => entry.machineId === selection.machineId);
  return (
    <main className="meridian-web-start meridian-web-start--devices">
      {current ? (
        <MachineSwitch directory={account} machineId={current.machineId} select={host.select} />
      ) : null}
      <p role="status">
        {current
          ? `Turn on Remote Control in Settings › Devices on ${formatWireString(current.name)}.`
          : "Sign in on a computer and turn on Remote Control in Settings › Devices."}
      </p>
      <WebDevices
        account={account}
        clockLocale={host.clockLocale}
        settingsTarget={host.settingsTarget}
      />
    </main>
  );
}
