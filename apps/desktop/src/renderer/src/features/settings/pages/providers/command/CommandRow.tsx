import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useMemo, useState, type ReactNode } from "react";
import {
  PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE,
  type ProviderPlaceReading,
  type ProviderPlaceRequest,
  type ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
import { providerInstalls, providerUpdates } from "#renderer/services/daemon/installation.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatDate, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useInstallation } from "./hooks/useInstallation.js";
import { InstallationOutcome } from "./InstallationOutcome.js";
import { commandVersion, installationWords, placeName } from "./place.js";

/** A command belongs to exactly one provider and place. Saving the path also checks it. */
export function CommandRow({
  section,
  reading,
  isStopped,
}: {
  readonly section: ProviderSection;
  readonly reading: ProviderPlaceReading;
  readonly isStopped: boolean;
}): ReactNode {
  const bridge = usePlatformBridge();
  const locale = useClockLocale();
  const { provider, name } = section;
  const { place, commandPath, installation, checkedAt, isChecking } = reading;
  const distro = typeof place === "object" ? place.distro : undefined;
  const label = placeName(place);
  const windows = place === "windows";
  const request = useMemo<ProviderPlaceRequest>(
    () => ({
      provider,
      ...(windows
        ? { place: "windows" as const }
        : distro === undefined
          ? {}
          : { place: { distro } }),
    }),
    [provider, windows, distro],
  );
  const install = useInstallation(providerInstalls, request);
  const update = useInstallation(providerUpdates, request);
  const key = JSON.stringify(["provider.update", provider, place]);
  const pathEdit = useRowEdit({ bridge, key, onAccepted: clearInterruptions });
  const { value: draft, publish: setDraft } = useSubjectScopedState<string | undefined>(
    bridge,
    key,
    () => undefined,
  );
  const [operation, setOperation] = useState<Operation>();
  const [failure, setFailure] = useState<{ action: string; refusal: ExtendedRefusal }>();
  const [confirmed, setConfirmed] = useState(false);
  const isInstalling = install.isStarting || install.frame?.state === "running";
  const isUpdating = update.isStarting || update.frame?.state === "running";
  const isBusy = operation !== undefined || pathEdit.pending || isUpdating || isInstalling;
  const value = draft ?? commandPath ?? "";
  // Keep an unfinished edit if the distribution stops. Check starts it with the saved path.
  const changed = !isStopped && value !== (commandPath ?? "");
  const checking = operation === "check" || pathEdit.pending || (isChecking && !changed);

  function clearInterruptions(): void {
    if (install.isInterrupted) install.clearInterruption();
    if (update.isInterrupted) update.clearInterruption();
  }

  function savePath(): void {
    if (isBusy || !changed) return;
    const next = value.trim() === "" ? null : value;
    setDraft(undefined);
    setConfirmed(false);
    setFailure(undefined);
    pathEdit.submit(() => callDaemon(bridge, "provider.update", { ...request, commandPath: next }));
  }

  async function run(action: Operation): Promise<void> {
    setOperation(action);
    setConfirmed(false);
    setFailure(undefined);
    const result = await (() => {
      switch (action) {
        case "check":
          return callDaemon(bridge, "provider.probe", request);
        case "install":
          return install.start();
        case "cancel":
          return callDaemon(bridge, "provider.install.stop", request);
        case "update":
          return update.start();
      }
    })();
    setOperation(undefined);
    if (result.status === "refused") {
      setFailure({ action, refusal: result.refusal });
      return;
    }
    clearInterruptions();
    if (action === "check") setConfirmed(true);
  }

  const error = failure?.refusal ?? install.refusal ?? update.refusal;
  const unavailable = installation?.state === "noBuildForSystem";
  const retryPath = isBusy || unavailable || isStopped ? undefined : pathEdit.retry;
  const installed = installation?.state === "installed";
  const canUpdate = installed && installation.canUpdate && !isStopped;
  const version = installed ? commandVersion(installation) : undefined;
  // An update can lose the command. A later install can also supersede an old failure.
  const lastUpdate = update.frame;
  const showUpdate =
    lastUpdate?.state === "notUpdated"
      ? !installed || version?.value === lastUpdate.version
      : installed &&
        (lastUpdate?.state !== "updated" || installation.parsedVersion === lastUpdate.toVersion) &&
        (lastUpdate?.state !== "current" ||
          (installation.parsedVersion === lastUpdate.version &&
            installation.latestVersion === undefined));
  const checkLabel = checkedAt === null ? "Check" : "Check again";
  const check = !unavailable && (
    <HoverLabel
      text={isStopped && distro !== undefined ? `Checking starts ${distro}.` : undefined}
      textRole="description"
    >
      <button
        type="button"
        className="meridian-settings-page__action meridian-action-button"
        disabled={isBusy || checking}
        aria-busy={checking}
        onMouseDown={(event) => {
          // A changed path is checked as it saves. Let the click commit it once, without a blur.
          if (changed && event.button === 0) event.preventDefault();
        }}
        onClick={() => (changed ? savePath() : void run("check"))}
      >
        {checking ? "Checking…" : checkLabel}
      </button>
    </HoverLabel>
  );
  const path = !unavailable && !isStopped && (
    <input
      className="meridian-form__input meridian-form__input--wire"
      aria-label={`${name} command ${label}`.trim()}
      value={value}
      placeholder="Auto-detect"
      autoComplete="off"
      spellCheck={false}
      disabled={isBusy}
      onChange={(event) => {
        pathEdit.clear();
        setDraft(event.target.value);
        setFailure(undefined);
        setConfirmed(false);
      }}
      onBlur={() => {
        if (changed) savePath();
        else setDraft(undefined);
      }}
      onKeyDown={(event) => {
        if (event.nativeEvent.isComposing) return;
        if (event.key === "Enter") {
          event.preventDefault();
          event.currentTarget.blur();
        }
        if (event.key === "Escape" && draft !== undefined) {
          event.stopPropagation();
          event.preventDefault();
          setDraft(undefined);
          setFailure(undefined);
        }
      }}
    />
  );
  const installLabel =
    place === undefined
      ? "Install"
      : place === "windows"
        ? "Install on Windows"
        : `Install in ${place.distro}`;
  const action = isInstalling ? (
    <button
      type="button"
      className="meridian-settings-page__action meridian-action-button"
      disabled={operation !== undefined}
      onClick={() => void run("cancel")}
    >
      Cancel
    </button>
  ) : installation?.state === "notInstalled" && !isChecking ? (
    <button
      type="button"
      className="meridian-settings-page__action meridian-action-button"
      disabled={isBusy || changed}
      aria-label={installLabel}
      onClick={() => void run("install")}
    >
      Install
    </button>
  ) : installed && (canUpdate || isUpdating) ? (
    <button
      type="button"
      className="meridian-settings-page__action meridian-action-button"
      disabled={isBusy || changed}
      aria-busy={isUpdating}
      onClick={() => void run("update")}
    >
      {isUpdating ? "Updating…" : "Update"}
    </button>
  ) : null;
  const settled = !isInstalling && !isUpdating;
  const updateResult = settled && showUpdate ? lastUpdate : undefined;
  const updateSucceeded = updateResult?.state === "updated" || updateResult?.state === "current";
  const outcome =
    settled && !installed && install.frame?.state === "failed" ? (
      <InstallationOutcome
        name={name}
        result={install.frame}
        isReplay={install.isReplay}
        showCommand={!isStopped}
      />
    ) : updateResult ? (
      <InstallationOutcome
        name={name}
        result={updateResult}
        isReplay={update.isReplay}
        showCommand={canUpdate}
      />
    ) : null;
  return (
    <div className="meridian-provider-command__place">
      <div className="meridian-provider-command__controls">
        <span className="meridian-provider-command__name">{label || "Command"}</span>
        {path}
        <div className="meridian-provider-command__version">
          {isInstalling ? (
            <span>Installing {name}…</span>
          ) : (
            <span>
              {version ? (
                <WireFigure {...version} />
              ) : (
                !checking && installationWords(installation?.state)
              )}
              {isStopped && checkedAt !== null && (
                <>
                  {" · checked "}
                  <WireFigure
                    value={formatDate(checkedAt, locale, "monthDay")}
                    hoverLabel={formatZonedDateTime(checkedAt, locale)}
                  />
                </>
              )}
            </span>
          )}
          {installed && installation.latestVersion !== undefined && (
            <span className="meridian-settings-provider__attention">
              Update available · <WireFigure value={installation.latestVersion} />
            </span>
          )}
          {updateSucceeded && outcome}
        </div>
        <div className="meridian-provider-command__actions">
          {check}
          {action}
        </div>
      </div>
      {!updateSucceeded && outcome}
      {confirmed && installed && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__aside"
          words={`Checked ${name}${label ? ` · ${label}` : ""}.`}
          politeness="polite"
        />
      )}
      {!error &&
        !pathEdit.refusal &&
        !isBusy &&
        (install.isInterrupted || update.isInterrupted) && (
          <AnnouncedLine
            element="p"
            className="meridian-settings-page__state meridian-settings-page__state--failed"
            words={`Couldn't confirm whether ${name} ${install.isInterrupted ? "installed" : "updated"}. Check the command before trying again.`}
            politeness="assertive"
          />
        )}
      {pathEdit.refusal && (
        <InlineRefusal
          isQuiet={!retryPath}
          code={pathEdit.refusal.code}
          attempt={pathEdit.refusal}
          detail={commandRefusal("save", pathEdit.refusal)}
          onTryAgain={retryPath}
        />
      )}
      {error !== undefined && (
        <InlineRefusal
          isQuiet
          code={error.code}
          attempt={error}
          detail={commandRefusal(failure?.action ?? "read progress", error)}
        />
      )}
    </div>
  );
}

type Operation = "check" | "install" | "cancel" | "update";

function commandRefusal(action: string, error: ExtendedRefusal): string {
  return error.code === PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE
    ? "Nothing runnable at that path."
    : (distributionRefusal(error) ?? refusedActWords(action, error));
}
