import "./RestoreBackups.css";

import { Button } from "@base-ui/react/button";
import { useState, type ReactNode } from "react";
import {
  BACKUP_MISSING_DISTRIBUTION_MESSAGE,
  type BackupListEntry,
  type DaemonBackupRestoredPayload,
  type OfflineBackupListing,
} from "@ai-sidekicks/contracts/daemon/backup";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { dayClockChangesAt, formatCount } from "#renderer/lib/wire/figures.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { TerminalDisconnectNotice } from "../TerminalDisconnectNotice.js";
import { BackupDetails, backupTime } from "./BackupDetails.js";
import { BackupFolderPicker } from "./BackupFolderPicker.js";

const ACTION = "meridian-settings-page__action meridian-action-button";
const STOPS =
  "Work in flight stops, and nothing new starts until the service is running again from that backup.";

/** Restore from the configured folder, or browse a drive without opening a damaged store. */
export function RestoreBackups(props: {
  readonly isConnected: boolean;
  readonly listing?: OfflineBackupListing | undefined;
  readonly disabled?: boolean;
  readonly onOpen?: () => void;
  readonly children?: ReactNode;
  readonly onRestored?: (words: string, keptParts: boolean) => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locale = useClockLocale();
  const latch = useGenerationLatch();
  const [expanded, setExpanded] = useState(false);
  const [folder, setFolder] = useState<FilePathRef>();
  const [confirming, setConfirming] = useState<{
    readonly backup: BackupListEntry;
    readonly folder: string;
    readonly isConnected: boolean;
  }>();
  const [isRestoring, setRestoring] = useState(false);
  const [failure, setFailure] = useState<Refusal>();
  const [result, setResult] = useState<string>();
  const isBrowsing = expanded && !props.isConnected && !isRestoring;
  const offline = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    isBrowsing ? (folder ?? "configured") : undefined,
    () =>
      isBrowsing
        ? new PushDrivenRead<OfflineBackupListing>({
            clock,
            origin: "backup-list",
            shouldRetryFailedReads: true,
            read: (signal) => bridge.daemon.readBackups(folder, signal),
            subscribe: () => () => undefined,
          })
        : undefined,
  );
  const listing = props.isConnected
    ? props.listing
    : offline.state.kind === "loaded"
      ? offline.state.value
      : undefined;
  const entries = expanded && !isRestoring ? (listing?.backups ?? []) : [];
  const now = useDrawnInstant(clock, entries, (instant) =>
    entries.length > 0 ? dayClockChangesAt(instant) : Number.POSITIVE_INFINITY,
  );
  const confirm = (backup: BackupListEntry): void => {
    const claim = latch.claim(bridge, "restore");
    if (claim === undefined) return;
    setRestoring(true);
    setFailure(undefined);
    const source = props.isConnected ? undefined : (folder ?? null);
    void bridge.daemon.requestRestore(backup.backupId, source).then(
      (restored) => {
        const words = restorationWords(restored);
        // The start after a successful offline restore can take the boot cover away first.
        props.onRestored?.(words, restored.keptDistributionParts !== undefined);
        claim.settle(() => {
          setResult(words);
          setRestoring(false);
          setExpanded(false);
          setConfirming(undefined);
        });
        claim.release();
      },
      (error: unknown) => {
        claim.settle(() => {
          setFailure(normalizeWireRejection("backup-restore", error));
          setRestoring(false);
          setConfirming(undefined);
        });
        claim.release();
      },
    );
  };
  const disabled = props.disabled === true || isRestoring;
  return (
    <div className="meridian-settings-restore">
      <div className="meridian-settings-page__actions">
        {props.children}
        <Button
          {...settingsControlAnchor(RUNTIME_CONTROLS.restore)}
          className={ACTION}
          aria-expanded={expanded}
          disabled={disabled}
          focusableWhenDisabled
          onClick={() => {
            if (!expanded) props.onOpen?.();
            setExpanded(!expanded);
            setConfirming(undefined);
            setResult(undefined);
            setFailure(undefined);
          }}
        >
          {RUNTIME_CONTROLS.restore.label}
        </Button>
      </div>
      {isRestoring ? (
        <AnnouncedLine element="p" words="Restoring the backup…" isBusy politeness="polite" />
      ) : null}
      {isBrowsing ? (
        <>
          <div className="meridian-settings-restore__row">
            <span>
              Backup folder {listing === undefined ? null : <WireFigure value={listing.folder} />}
            </span>
            <BackupFolderPicker
              disabled={disabled}
              onPick={(picked) => {
                setFolder(picked);
                setConfirming(undefined);
                setFailure(undefined);
                if (picked === folder) offline.read?.refresh("user-request");
              }}
            />
          </div>
          {offline.state.kind === "failed" ? (
            <InlineRefusal
              code={offline.state.refusal.code}
              detail="Couldn't load backups"
              isQuiet
              onTryAgain={
                offline.state.retryStanding === "spent"
                  ? () => offline.read?.refresh("user-request")
                  : undefined
              }
            />
          ) : offline.state.kind === "not-loaded" ? (
            <LoadingNotice clock={clock} placement="inline" title="Loading…" />
          ) : null}
        </>
      ) : null}
      {expanded && !isRestoring && listing !== undefined ? (
        entries.length === 0 ? (
          <p className="meridian-settings-page__aside">No backup yet</p>
        ) : (
          <ul className="meridian-settings-restore__list">
            {entries.map((entry, index) => {
              const time = backupTime(entry, now, locale);
              const question = `Restore the backup from ${time}?`;
              const isSelected =
                confirming?.backup.backupId === entry.backupId &&
                confirming.backup.takenAt === entry.takenAt &&
                confirming.folder === listing.folder &&
                confirming.isConnected === props.isConnected;
              return (
                <li key={`${entry.backupId}-${String(index)}`}>
                  <div className="meridian-settings-restore__row">
                    <BackupDetails backup={entry} now={now} locale={locale} showVersion />
                    {isSelected ? null : (
                      <Button
                        className={ACTION}
                        disabled={disabled}
                        focusableWhenDisabled
                        aria-label={`Restore the backup from ${time}`}
                        onClick={() => {
                          setFailure(undefined);
                          setConfirming({
                            backup: entry,
                            folder: listing.folder,
                            isConnected: props.isConnected,
                          });
                        }}
                      >
                        Restore
                      </Button>
                    )}
                  </div>
                  {isSelected ? (
                    <div className="meridian-settings-page__state">
                      <AnnouncedLine
                        element="p"
                        words={`${question} ${STOPS}`}
                        politeness="polite"
                      />
                      {props.isConnected ? <TerminalDisconnectNotice /> : null}
                      <div className="meridian-settings-page__actions">
                        <Button className={ACTION} onClick={() => setConfirming(undefined)}>
                          Cancel
                        </Button>
                        <Button
                          className={`${ACTION} meridian-settings-page__action--destructive`}
                          disabled={disabled}
                          focusableWhenDisabled
                          onClick={() => confirm(entry)}
                        >
                          Restore
                        </Button>
                      </div>
                    </div>
                  ) : null}
                </li>
              );
            })}
          </ul>
        )
      ) : null}
      {failure === undefined ? null : <InlineRefusal {...failure} />}
      {result === undefined ? null : (
        <AnnouncedLine element="p" words={result} politeness="polite" />
      )}
    </div>
  );
}

function restorationWords(restored: DaemonBackupRestoredPayload): string {
  const kept = restored.keptDistributionParts;
  if (kept === undefined) return "The background service is restarting from that backup.";
  return kept
    .map(({ distro, sessionCount }) => {
      const count = `${formatCount(sessionCount)} ${sessionCount === 1 ? "session" : "sessions"}`;
      return BACKUP_MISSING_DISTRIBUTION_MESSAGE.replace("{sessions}", count).replace(
        "{distro}",
        () => distro,
      );
    })
    .join(" ");
}
