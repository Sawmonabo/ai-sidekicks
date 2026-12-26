import { Button } from "@base-ui/react/button";
import { useId, useState } from "react";
import type { DaemonBackupReadResponse } from "@ai-sidekicks/contracts/daemon/backup";
import { MACHINE_SETTINGS_DEFAULTS } from "@ai-sidekicks/contracts/machine/settings";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { connectionPreventedSend, refusedActWords } from "#renderer/lib/code-words.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { dayClockChangesAt, formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { REQUEST_UNSENDABLE_CODE } from "#shared/daemon/forwarding.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { BackupDetails, backupTime } from "./BackupDetails.js";
import { BackupFolderPicker } from "./BackupFolderPicker.js";
import { RestoreBackups } from "./RestoreBackups.js";
import { useBackups } from "./hooks/useBackups.js";
import { useRestoreBackup } from "./hooks/useRestoreBackup.js";

/** Automatic and one-off backups share a folder. Restore remains available with the service down. */
export function BackupsBlock(props: { readonly context: SettingsPageContext }): React.JSX.Element {
  const { bridge, mainProcessState } = props.context;
  const isConnected = mainProcessState.connection.kind === "connected";
  const clock = useClock();
  const settings = useMachineSettings(bridge);
  const delayed = useSettingsFileLoadingDelay(settings.snapshot, clock);
  const backup = settings.settings.backup;
  const { state, readAgain, feedFailure, reopen } = useBackups(bridge, isConnected, backup.folder);
  const response = state.kind === "loaded" ? state.value : undefined;
  const listing = response?.location.listing;
  const folderControlId = useId();
  const refusedField = settings.refusalFor("backup")?.backupField;
  const latch = useGenerationLatch();
  const [request, setRequest] = useState<"starting" | "requested" | ExtendedRefusal>();
  const isStarting = request === "starting";
  const failure = typeof request === "object" ? request : undefined;
  // A lost reply can come after copying has begun. Sending again could queue another copy.
  const unsent =
    failure !== undefined &&
    (failure.code === REQUEST_UNSENDABLE_CODE ||
      connectionPreventedSend(failure.code, failure.reason));
  const isPending = settings.isPending("backup");
  const { state: restore, operation } = useRestoreBackup(bridge);
  const disabled = !isConnected || isPending || isStarting || restore.kind === "restoring";
  const start = (): void => {
    if (disabled) return;
    const claim = latch.claim(bridge, "backup");
    if (claim === undefined) return;
    setRequest("starting");
    void callDaemon(bridge, "daemon.backup.start", {}).then((reply) => {
      claim.settle(() => {
        setRequest(reply.status === "served" ? "requested" : reply.refusal);
      });
      claim.release();
    });
  };
  const folder = listing?.folder ?? backup.folder;
  const writeRefusal = (field: keyof typeof backup) => (refusal: Refusal) =>
    refusedField === field ? (
      <InlineRefusal
        {...refusal}
        isQuiet={disabled}
        onTryAgain={disabled ? undefined : () => settings.retry("backup")}
      />
    ) : null;
  return (
    <section className="meridian-settings-page__block" aria-label="Backups">
      <h3 className="meridian-settings-page__section-head">Backups</h3>
      <MachineSettingRow
        preferences={settings}
        member="backup"
        control={RUNTIME_CONTROLS.backups}
        descriptionLines={[]}
        isPastLoadingDelay={delayed}
        renderWriteRefusal={writeRefusal("automatic")}
        renderControlRow={() => (
          <PreferenceToggleRow
            control={RUNTIME_CONTROLS.backups}
            checked={backup.automatic}
            checkedByDefault={MACHINE_SETTINGS_DEFAULTS.backup.automatic}
            isPending={disabled}
            onCheckedChange={(automatic) => {
              setRequest(undefined);
              settings.choose("backup", { automatic });
            }}
          />
        )}
      />
      <MachineSettingRow
        preferences={settings}
        member="backup"
        control={RUNTIME_CONTROLS.backupFolder}
        descriptionLines={[]}
        isPastLoadingDelay={delayed}
        renderWriteRefusal={writeRefusal("folder")}
        renderControlRow={() => (
          <PreferenceRow
            control={RUNTIME_CONTROLS.backupFolder}
            controlElementId={folderControlId}
            changedFromDefault={
              backup.folder === MACHINE_SETTINGS_DEFAULTS.backup.folder
                ? undefined
                : { defaultDescription: "Backups in the service data folder by default" }
            }
            descriptionLines={folder === null ? [] : [<WireFigure key="folder" value={folder} />]}
            renderControl={(describedBy) => (
              <BackupFolderPicker
                id={folderControlId}
                disabled={disabled}
                describedBy={describedBy}
                onPick={(chosen) => {
                  if (operation.snapshot().kind === "restoring") return;
                  setRequest(undefined);
                  settings.choose("backup", { folder: chosen });
                }}
              />
            )}
          />
        )}
      />
      {state.kind === "loaded" && state.value.location.status === "unavailable" ? (
        <InlineRefusal
          code={state.value.location.status}
          detail="Couldn't read backup folder"
          isQuiet
          onTryAgain={state.retryStanding === "spent" ? readAgain : undefined}
        />
      ) : null}
      {listing?.folderOnServiceDisk === true ? (
        <p className="meridian-settings-page__aside">
          Choose another drive to protect against losing this disk
        </p>
      ) : null}
      {response !== undefined ? (
        <StandingContent>
          <LastBackup response={response} />
        </StandingContent>
      ) : state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail="Couldn't load backups"
          isQuiet
          onTryAgain={state.retryStanding === "spent" ? readAgain : undefined}
        />
      ) : isConnected ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : null}
      {feedFailure === undefined ? null : (
        <InlineRefusal
          code={feedFailure.refusal.code}
          detail="Backup updates paused"
          isQuiet
          onTryAgain={feedFailure.standing === "spent" ? reopen : undefined}
        />
      )}
      <RestoreBackups
        isConnected={isConnected}
        onOpen={() => {
          setRequest(undefined);
          readAgain();
        }}
        listing={listing}
        disabled={isPending || isStarting || (isConnected && listing === undefined)}
      >
        <Button
          {...settingsControlAnchor(RUNTIME_CONTROLS.backupNow)}
          className="meridian-settings-page__action meridian-action-button"
          disabled={disabled}
          focusableWhenDisabled
          onClick={start}
        >
          {RUNTIME_CONTROLS.backupNow.label}
        </Button>
      </RestoreBackups>
      {failure === undefined ? null : (
        <InlineRefusal
          code={failure.code}
          detail={refusedActWords(unsent ? "request backup" : "confirm backup request", failure)}
          isQuiet={!unsent || disabled}
          onTryAgain={unsent && !disabled ? start : undefined}
          action={
            !unsent && isConnected ? (
              <TryAgainButton
                word="Check again"
                onPress={() => {
                  setRequest(undefined);
                  readAgain();
                }}
              />
            ) : undefined
          }
        />
      )}
      {request === "requested" && isConnected ? (
        <AnnouncedLine element="p" words="Backup requested" politeness="polite" />
      ) : null}
    </section>
  );
}

function LastBackup({
  response,
}: {
  readonly response: DaemonBackupReadResponse;
}): React.JSX.Element | null {
  const locale = useClockLocale();
  const { lastRun, location } = response;
  const backups = location.listing?.backups;
  // A clock change can reorder the list. Use a manifest for the recorded run only
  // when it identifies one copy. A folder without that run has its own latest copy.
  const matches =
    lastRun?.outcome === "completed"
      ? backups?.filter((entry) => entry.backupId === lastRun.backupId)
      : undefined;
  const recorded = lastRun?.outcome === "completed" && matches?.length !== 0;
  const backup = recorded
    ? {
        takenAt: matches?.length === 1 ? matches[0]!.takenAt : lastRun.finishedAt,
        totalBytes: lastRun.totalBytes,
      }
    : backups?.[0];
  const now = useDrawnInstant(useClock(), [response], (instant) =>
    backup === undefined || lastRun?.outcome === "failed"
      ? Number.POSITIVE_INFINITY
      : dayClockChangesAt(instant),
  );
  if (lastRun?.outcome === "failed") {
    return (
      <AnnouncedLine
        element="p"
        className="meridian-settings-page__state meridian-settings-page__state--failed"
        words={`The last backup did not finish: ${lastRun.message}`}
        attempt={lastRun.eventId}
        politeness="assertive"
      />
    );
  }
  if (backup === undefined) {
    return location.status === "unavailable" ? null : (
      <p className="meridian-settings-page__state">No backup yet</p>
    );
  }
  const time = backupTime(backup, now, locale);
  return (
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__state"
      words={`Last backup ${time} · ${formatByteQuantity(backup.totalBytes).text}`}
      attempt={recorded ? lastRun.eventId : backups?.[0]?.backupId}
      politeness="polite"
    >
      Last backup <BackupDetails backup={backup} now={now} locale={locale} />
    </AnnouncedLine>
  );
}
