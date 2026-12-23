import { useMemo, useState, type ReactNode } from "react";
import type { ProviderInstallUpdateProgress } from "@ai-sidekicks/contracts/provider/install";
import {
  PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE,
  type ProviderInstallation,
  type ProviderPlaceReading,
  type ProviderPlaceRequest,
  type ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
import { PROVIDER_INSTALL_STREAM, PROVIDER_UPDATE_STREAM } from "#shared/daemon/streams.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatDate } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useInstallation } from "./hooks/useInstallation.js";
import { placeName } from "./place.js";

/** A command belongs to exactly one provider and place. A stopped distribution needs a press. */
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
  const { place, commandPath, installation, checkedAt } = reading;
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
  const install = useInstallation(PROVIDER_INSTALL_STREAM, request);
  const update = useInstallation(PROVIDER_UPDATE_STREAM, request);
  const [draft, setDraft] = useState<string>();
  const [operation, setOperation] = useState<Operation>();
  const [failure, setFailure] = useState<{ action: string; refusal: ExtendedRefusal }>();
  const [confirmed, setConfirmed] = useState(false);
  const isInstalling = install.frame?.state === "running";
  const isUpdating = update.frame?.state === "running";
  const isBusy = operation !== undefined || isUpdating || isInstalling;
  const value = draft ?? commandPath ?? "";
  const changed = value !== (commandPath ?? "");

  async function run(action: Operation): Promise<void> {
    setOperation(action);
    setConfirmed(false);
    setFailure(undefined);
    const result = await (() => {
      switch (action) {
        case "save":
          return callDaemon(bridge, "provider.update", {
            ...request,
            commandPath: value.trim() === "" ? null : value,
          });
        case "check":
          return callDaemon(bridge, "provider.probe", request);
        case "install":
          return callDaemon(bridge, "provider.install.start", request);
        case "cancel":
          return callDaemon(bridge, "provider.install.stop", request);
        case "update":
          return callDaemon(bridge, "provider.installUpdate.start", request);
      }
    })();
    setOperation(undefined);
    if (result.status === "refused") {
      setFailure({ action, refusal: result.refusal });
      return;
    }
    if (action === "save") setDraft(undefined);
    if (action === "check") setConfirmed(true);
  }

  const error = failure?.refusal ?? install.refusal ?? update.refusal;
  const unavailable = installation?.state === "noBuildForSystem";
  // A single installation already carries its version beside the provider's name.
  const showReading = place !== undefined || installation?.state !== "installed";
  const checkLabel = checkedAt === null ? "Check" : "Check again";
  return (
    <div className="meridian-provider-command__place">
      <div className="meridian-provider-command__controls">
        {label !== "" && <span>{label}</span>}
        {!unavailable && (
          <input
            className="meridian-form__input meridian-form__input--wire"
            aria-label={`${name} command ${label}`.trim()}
            value={value}
            placeholder="Auto-detect"
            autoComplete="off"
            spellCheck={false}
            disabled={isBusy}
            onChange={(event) => {
              setDraft(event.target.value);
              setFailure(undefined);
              setConfirmed(false);
            }}
            onKeyDown={(event) => {
              if (event.key === "Enter" && changed) {
                event.preventDefault();
                void run("save");
              }
              if (event.key === "Escape" && draft !== undefined) {
                event.stopPropagation();
                event.preventDefault();
                setDraft(undefined);
                setFailure(undefined);
              }
            }}
          />
        )}
        {changed && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={isBusy}
            onClick={() => {
              void run("save");
            }}
          >
            Save
          </button>
        )}
        {showReading && (
          <span>
            {readingWords(installation)}
            {isStopped && checkedAt !== null ? ` · checked ${formatDate(checkedAt, locale)}` : ""}
          </span>
        )}
        {!unavailable && (
          <button
            type="button"
            className="meridian-clickable-word"
            title={isStopped && distro !== undefined ? `Checking starts ${distro}.` : undefined}
            disabled={isBusy || changed}
            onClick={() => {
              void run("check");
            }}
          >
            {operation === "check" ? "Checking…" : checkLabel}
          </button>
        )}
        {isInstalling ? (
          <>
            <span>Installing {name}…</span>
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={operation !== undefined}
              onClick={() => {
                void run("cancel");
              }}
            >
              Cancel
            </button>
          </>
        ) : installation?.state === "notInstalled" ? (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={isBusy || changed}
            onClick={() => {
              void run("install");
            }}
          >
            {place === undefined
              ? "Install"
              : place === "windows"
                ? "Install on Windows"
                : `Install in ${place.distro}`}
          </button>
        ) : null}
        {installation?.state === "installed" && (
          <>
            {installation.latestVersion !== undefined && (
              <span>
                Update available · <WireFigure value={installation.latestVersion} />
              </span>
            )}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={isBusy || changed}
              onClick={() => {
                void run("update");
              }}
            >
              {isUpdating ? "Updating…" : "Update"}
            </button>
          </>
        )}
      </div>
      {confirmed && installation?.state === "installed" && (
        <span role="status">{name} was checked again where it lives now.</span>
      )}
      {install.frame?.state === "failed" && installation?.state !== "installed" && (
        <div role="alert">
          {name} did not install: {install.frame.reason}
          <pre>{install.frame.command}</pre>
        </div>
      )}
      {installation?.state === "installed" &&
        update.frame !== undefined &&
        updateOutcome(name, update.frame)}
      {error !== undefined && (
        <InlineRefusal
          isQuiet
          code={error.code}
          attempt={error}
          detail={
            error.code === PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE
              ? "Nothing runnable at that path."
              : (distributionRefusal(error) ??
                refusedActWords(failure?.action ?? "read progress", error))
          }
        />
      )}
    </div>
  );
}

type Operation = "check" | "save" | "install" | "cancel" | "update";

function readingWords(installation: ProviderInstallation | null): ReactNode {
  if (installation === null) return "Not checked yet";
  switch (installation.state) {
    case "installed":
      return <WireFigure value={installation.rawVersion} />;
    case "notInstalled":
      return "Not installed.";
    case "indeterminate":
      return "Cannot tell right now.";
    case "noBuildForSystem":
      return "No build for this system.";
    case "distributionNeedsWsl2":
      return "Needs WSL 2";
  }
}

function updateOutcome(name: string, result: ProviderInstallUpdateProgress): ReactNode {
  switch (result.state) {
    case "running":
      return null;
    case "updated":
      return (
        <span role="status">
          Updated · {result.fromVersion} → {result.toVersion}
        </span>
      );
    case "current":
      return <span role="status">Up to date · {result.version}</span>;
    case "notUpdated":
      return (
        <div role="alert">
          {name} did not update: {result.reason}
          <pre>{result.command}</pre>
        </div>
      );
    case "needsAdministrator":
      return (
        <div>
          This update needs an administrator.<pre>{result.command}</pre>
        </div>
      );
  }
}
