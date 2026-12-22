import { Button } from "@base-ui/react/button";
import { useState } from "react";
import type { DaemonBackupReadResponse } from "@ai-sidekicks/contracts/daemon/backup";
import { MACHINE_SETTINGS_DEFAULTS } from "@ai-sidekicks/contracts/machine/settings";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { MachineSettingRow } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { dayClockChangesAt, formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { BackupDetails, backupTime } from "./BackupDetails.js";
import { BackupFolderPicker } from "./BackupFolderPicker.js";
import { RestoreBackups } from "./RestoreBackups.js";
import { useBackups } from "./hooks/useBackups.js";

/** Automatic and one-off backups share a folder. Restore remains available with the service down. */
export function BackupsBlock(props: { readonly context: SettingsPageContext }): React.JSX.Element {
  const { bridge, mainProcessState } = props.context;
  const isConnected = mainProcessState.connection.kind === "connected";
  const clock = useClock();
  const settings = useMachineSettings(bridge);
  const delayed = useSettingsFileLoadingDelay(settings.snapshot, clock);
  const backup = settings.settings.backup;
  const { state, readAgain, feedFailure, reopen } = useBackups(bridge, isConnected, backup.folder);
  const listing = state.kind === "loaded" ? state.value : undefined;
  const latch = useGenerationLatch();
  const [failure, setFailure] = useState<Refusal>();
  const [isStarting, setStarting] = useState(false);
  const [requested, setRequested] = useState<{ readonly lastRun: string | undefined }>();
  const lastRun = listing?.lastRun?.finishedAt;
  const isPending = settings.isPending("backup");
  const disabled = !isConnected || isPending || isStarting;
  const start = (): void => {
    const claim = latch.claim(bridge, "backup");
    if (claim === undefined) return;
    setStarting(true);
    setFailure(undefined);
    setRequested(undefined);
    void callDaemon(bridge, "daemon.backup.start", {}).then((reply) => {
      claim.settle(() => {
        setStarting(false);
        if (reply.status === "refused") {
          setFailure(reply.refusal);
        } else {
          setRequested({ lastRun });
        }
      });
      claim.release();
    });
  };
  const folder = listing?.folder ?? backup.folder;
  return (
    <section className="meridian-settings-page__block" aria-label="Backups">
      <h3 className="meridian-settings-page__section-head">Backups</h3>
      <MachineSettingRow
        preferences={settings}
        member="backup"
        control={RUNTIME_CONTROLS.backups}
        descriptionLines={[]}
        isPastLoadingDelay={delayed}
        renderControlRow={() => (
          <PreferenceToggleRow
            control={RUNTIME_CONTROLS.backups}
            checked={backup.automatic}
            checkedByDefault={MACHINE_SETTINGS_DEFAULTS.backup.automatic}
            isPending={disabled}
            onCheckedChange={(automatic) => settings.choose("backup", { ...backup, automatic })}
          />
        )}
      />
      <PreferenceRow
        control={RUNTIME_CONTROLS.backupFolder}
        controlElementId={undefined}
        changedFromDefault={undefined}
        descriptionLines={folder === null ? [] : [<WireFigure key="folder" value={folder} />]}
        renderControl={(describedBy) => (
          <BackupFolderPicker
            disabled={disabled || settings.snapshot.reading === undefined}
            describedBy={describedBy}
            onPick={(chosen) => settings.choose("backup", { ...backup, folder: chosen })}
          />
        )}
      />
      {listing?.folderOnServiceDisk === true ? (
        <p className="meridian-settings-page__aside">
          Backups on this disk undo a bad update or a mistaken delete. Only a folder on another
          drive protects against losing the disk.
        </p>
      ) : null}
      {listing !== undefined ? (
        <StandingContent>
          <LastBackup listing={listing} />
        </StandingContent>
      ) : state.kind === "failed" ? (
        <InlineRefusal {...state.refusal} onTryAgain={readAgain} />
      ) : isConnected ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : null}
      {feedFailure === undefined ? null : <InlineRefusal {...feedFailure} onTryAgain={reopen} />}
      <RestoreBackups
        isConnected={isConnected}
        onOpen={readAgain}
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
      {failure === undefined ? null : <InlineRefusal {...failure} />}
      {requested !== undefined && requested.lastRun === lastRun && isConnected ? (
        <AnnouncedLine
          element="p"
          words="Backup requested."
          attempt={requested}
          politeness="polite"
        />
      ) : null}
    </section>
  );
}

function LastBackup({
  listing,
}: {
  readonly listing: DaemonBackupReadResponse;
}): React.JSX.Element {
  const locale = useClockLocale();
  const backup = listing.backups[0];
  const now = useDrawnInstant(useClock(), [backup], (instant) =>
    backup === undefined ? Number.POSITIVE_INFINITY : dayClockChangesAt(instant),
  );
  if (listing.lastRun?.outcome === "failed") {
    return (
      <AnnouncedLine
        element="p"
        className="meridian-settings-page__state meridian-settings-page__state--failed"
        words={`The last backup did not finish: ${listing.lastRun.message}`}
        politeness="assertive"
      />
    );
  }
  if (backup === undefined) return <p className="meridian-settings-page__state">No backup yet</p>;
  const time = backupTime(backup, now, locale);
  return (
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__state"
      words={`Last backup ${time} · ${formatByteQuantity(backup.totalBytes).text}`}
      politeness="polite"
    >
      Last backup <BackupDetails backup={backup} now={now} locale={locale} />
    </AnnouncedLine>
  );
}
