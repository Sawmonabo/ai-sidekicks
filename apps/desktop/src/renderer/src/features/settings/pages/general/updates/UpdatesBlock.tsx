// Where the update stands, and who decides when it lands.
//
// The read-out renders exactly the members of the `UpdateState` union on the preload contract.
// Nothing downloads or restarts without a press: the check control exists only before an update
// is found, the download control only on the `available` arm and the restart control only on
// `ready`, the updater's word that the download completed. A restart waits for running
// work and offers Cancel until admission closes. The console never derives
// readiness from a percent, and only `downloading` carries one and renders a bar. A failure the
// updater reports offers `Try again`, which does the failed step again. A control whose call
// fails draws a fixed line for that control under the controls, which stay drawn. Under the
// read-out, app update checks and automatic provider CLI installs have independent switches.
// Each row uses the page's shared settings loading delay.

import { useState, type ReactNode } from "react";
import type { UpdateFailedStep } from "#shared/preload-api.js";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { RouteNavigation } from "#renderer/components/RouteLink/RouteLink.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { joinFigureSentence } from "#renderer/lib/figure-sentence.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { MachineSettingSwitchRow } from "#renderer/features/settings/components/MachineSettingSwitchRow.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { UpdaterCalls, UpdateReading } from "#renderer/store/update/reading.js";
import { UPDATER_UNREACHABLE_DETAIL } from "#renderer/store/update/unreachable.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import {
  GENERAL_CONTROLS,
  UPDATE_CONTROLS,
  UPDATES_HEADING,
  updateControlFor,
} from "../controls.js";
import { updateStateLines } from "./state-words.js";
import { UpdateReadOut } from "./UpdateReadOut.js";

import "./UpdatesBlock.css";

/** The subsystem a refused updater control names as its author. */
const UPDATER_CONTROL_ORIGIN = "updater-control";

/** The code a rejected updater control is reported under. */
const UPDATER_CONTROL_FAILED = "updater-control-failed";

/** What the update block is handed. */
export interface UpdatesBlockProps {
  readonly navigation: RouteNavigation;
  /** The shared updater reading, also shown on every window's rail. */
  readonly reading: UpdateReading;
  /** The version this install runs, which the idle line names as the newest seen. */
  readonly runningVersion: string;
  /** Reads the updater's state again after a failed read. */
  readonly onReadAgain: () => void;
  /** The updater's controls the block's presses call. */
  readonly updater: UpdaterCalls;
  /** App updates belong to this install even while browsing another computer. */
  readonly install: Pick<UpdatesBlockProps, "preferences" | "isPastLoadingDelay">;
  /** Provider updates belong to the selected machine. */
  readonly preferences: Pick<
    MachineSettingsBinding,
    "snapshot" | "settings" | "isPending" | "refusalFor" | "choose" | "retry" | "readAgain"
  >;
  /** Whether the page's one loading delay has run out while the settings file is unread. */
  readonly isPastLoadingDelay: boolean;
}

/** Machine updates are available even when this browser receives the app from its relay. */
export function UpdatesBlock(
  props: UpdatesBlockProps | Pick<UpdatesBlockProps, "preferences" | "isPastLoadingDelay">,
): ReactNode {
  return (
    <section className="meridian-settings-page__block" aria-label={UPDATES_HEADING}>
      {"reading" in props ? (
        <InstallUpdates {...props} />
      ) : (
        <>
          <h3 className="meridian-settings-page__section-head">{UPDATES_HEADING}</h3>
          <p className="meridian-settings-page__aside">
            This page is the version the relay serves.
          </p>
        </>
      )}
      <MachineSettingSwitchRow
        preferences={props.preferences}
        member="providerUpdatesAutomatic"
        control={GENERAL_CONTROLS.automaticallyUpdateProviderClis}
        isPastLoadingDelay={props.isPastLoadingDelay}
      />
    </section>
  );
}

function InstallUpdates(props: UpdatesBlockProps): ReactNode {
  const { reading, updater, install } = props;
  const clock = useClock();
  const clockLocale = useClockLocale();
  // The state the first read lands on stands; a later change of state is said.
  useAnnounceWhenChanged(
    updateSettlementSentence(reading, props.runningVersion, clockLocale),
    "polite",
    { isReadSettlement: true },
  );
  const control = updateControlFor(reading);
  const checking = reading.kind === "state" && reading.state.status === "checking";
  const [controlRefusal, setControlRefusal] = useState<Refusal | undefined>(undefined);
  const press = (request: () => Promise<void>, failedDetail: string): void => {
    setControlRefusal(undefined);
    request().catch(() => {
      setControlRefusal(refuse(UPDATER_CONTROL_ORIGIN, UPDATER_CONTROL_FAILED, failedDetail));
    });
  };

  return (
    <>
      <div className="meridian-settings-updates">
        <div className="meridian-settings-updates__status">
          <h3
            className="meridian-settings-page__section-head"
            {...(checking ? settingsControlAnchor(UPDATE_CONTROLS.check, "self") : {})}
          >
            {UPDATES_HEADING}
          </h3>
          {reading.kind === "state" && reading.state.staged && (
            <p className="meridian-settings-page__aside">
              Update <WireFigure value={reading.state.staged.version} /> was downloaded. This app is
              still running <WireFigure value={props.runningVersion} />.
            </p>
          )}
          <UpdateReadOut
            navigation={props.navigation}
            reading={reading}
            runningVersion={props.runningVersion}
            clock={clock}
            onReadAgain={props.onReadAgain}
            onTryAgain={() => {
              if (reading.kind === "state" && reading.state.status === "error") {
                const { request, failedDetail } = stepAgain(updater, reading.state.step);
                press(request, failedDetail);
              }
            }}
          />
        </div>
        {control === UPDATE_CONTROLS.check ? (
          <button
            {...(checking ? {} : settingsControlAnchor(control))}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            // A check in flight is not asked for twice.
            disabled={checking}
            onClick={() => {
              press(() => updater.requestCheck(), UPDATER_UNREACHABLE_DETAIL.check);
            }}
          >
            {control.label}
          </button>
        ) : null}
        {control === UPDATE_CONTROLS.download ? (
          <button
            {...settingsControlAnchor(control)}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            onClick={() => {
              press(() => updater.requestDownload(), UPDATER_UNREACHABLE_DETAIL.download);
            }}
          >
            {control.label}
          </button>
        ) : null}
        {control === UPDATE_CONTROLS.cancel ? (
          <button
            {...settingsControlAnchor(control)}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            onClick={() => press(() => updater.cancelRestart(), "Couldn't cancel restart")}
          >
            {control.label}
          </button>
        ) : null}
        {control === UPDATE_CONTROLS.restart ? (
          <button
            {...settingsControlAnchor(control)}
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            onClick={() => {
              press(() => updater.requestRestart(), UPDATER_UNREACHABLE_DETAIL.restart);
            }}
          >
            {control.label}
          </button>
        ) : null}
      </div>
      {controlRefusal === undefined ? null : (
        <InlineRefusal
          code={controlRefusal.code}
          detail={controlRefusal.detail}
          attempt={controlRefusal}
        />
      )}

      <MachineSettingSwitchRow
        preferences={install.preferences}
        member="updatesAutomatic"
        control={GENERAL_CONTROLS.checkForUpdatesAutomatically}
        isPastLoadingDelay={install.isPastLoadingDelay}
      />
    </>
  );
}

/** The call that does a failed step again, and the sentence drawn when main does not answer it. */
function stepAgain(
  updater: UpdaterCalls,
  step: UpdateFailedStep,
): { readonly request: () => Promise<void>; readonly failedDetail: string } {
  switch (step) {
    case "check":
      return {
        request: () => updater.requestCheck(),
        failedDetail: UPDATER_UNREACHABLE_DETAIL.check,
      };
    case "download":
    case "verify":
      return {
        request: () => updater.requestDownload(),
        failedDetail: UPDATER_UNREACHABLE_DETAIL.download,
      };
    case "restart":
      return {
        request: () => updater.requestRestart(),
        failedDetail: UPDATER_UNREACHABLE_DETAIL.restart,
      };
  }
}

/**
 * The one sentence this block announces, the settled state's drawn line, or `undefined` while no
 * state has settled; a refused read and the updater's failure are drawn as lines that speak for
 * themselves, so the sentence settles on `null` there.
 */
function updateSettlementSentence(
  reading: UpdateReading,
  runningVersion: string,
  clockLocale: string,
): string | null | undefined {
  if (reading.kind === "not-read") {
    return undefined;
  }
  if (reading.kind === "failed" || reading.state.status === "error") {
    return null;
  }
  return updateStateLines(reading.state, runningVersion, clockLocale)
    .map(joinFigureSentence)
    .join(" · ");
}
