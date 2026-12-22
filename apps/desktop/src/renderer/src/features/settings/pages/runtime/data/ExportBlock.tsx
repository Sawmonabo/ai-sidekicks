import type { ReactNode } from "react";
import type { SupportedPlatform } from "@ai-sidekicks/contracts/platform";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { formatByteQuantity, formatCount } from "#renderer/lib/wire/figures.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { useDataExport } from "./hooks/useDataExport.js";

const REVEAL_WORDS: Readonly<Record<SupportedPlatform, string>> = {
  darwin: "Show in Finder",
  win32: "Show in File Explorer",
  linux: "Show in Folder",
};

/** Export to the folder chosen in the native dialog, retaining its token for the reveal action. */
export function ExportBlock(): ReactNode {
  const bridge = usePlatformBridge();
  const { progress, pending, isRunning, failure, cancelFailure, start, resume, cancel, reveal } =
    useDataExport();
  const size =
    progress?.state === "completed" ? formatByteQuantity(progress.totalBytes) : undefined;
  return (
    <section className="meridian-settings-page__block">
      <PreferenceRow
        control={RUNTIME_CONTROLS.exportAllData}
        controlElementId={undefined}
        descriptionLines={[
          "Everything the app keeps, as a folder: sessions, files, sidekicks, workflows and accounts. No settings, passwords or tokens.",
        ]}
        changedFromDefault={undefined}
        renderControl={(description) => (
          <button
            type="button"
            aria-describedby={description}
            className="meridian-settings-page__action meridian-action-button"
            disabled={pending !== undefined}
            onClick={isRunning ? cancel : start}
          >
            {isRunning ? (pending ? "Canceling…" : "Cancel") : "Export…"}
          </button>
        )}
      />
      {isRunning && (
        <div className="meridian-settings-page__state">
          <AnnouncedLine
            element="span"
            politeness="polite"
            words={
              progress?.state === "running"
                ? `Exporting · ${formatCount(progress.sessionsExported)} of ${formatCount(progress.sessionsTotal)} sessions`
                : "Exporting…"
            }
          />
          <progress
            className="meridian-settings-page__progress"
            aria-label="Exporting"
            {...(progress?.state === "running" && progress.sessionsTotal > 0
              ? { value: progress.sessionsExported, max: progress.sessionsTotal }
              : {})}
          />
        </div>
      )}
      {progress?.state === "completed" && size && (
        <div className="meridian-settings-page__prose">
          <AnnouncedLine
            element="p"
            words={`Exported to ${progress.path} · ${size.text}`}
            politeness="polite"
          >
            Exported to <WireFigure value={progress.path} /> ·{" "}
            <WireFigure value={size.text} hoverLabel={size.exactText} />{" "}
            <button className="meridian-clickable-word" type="button" onClick={reveal}>
              {REVEAL_WORDS[bridge.app.platform]}
            </button>
          </AnnouncedLine>
          <p>The export is not encrypted; keep it somewhere safe.</p>
        </div>
      )}
      {progress?.state === "canceled" && (
        <AnnouncedLine element="p" words={`Export canceled · ${progress.path}`} politeness="polite">
          Export canceled · <WireFigure value={progress.path} />
        </AnnouncedLine>
      )}
      {cancelFailure && <InlineRefusal {...cancelFailure} onTryAgain={cancel} />}
      {failure && (
        <InlineRefusal
          {...failure}
          onTryAgain={isRunning ? resume : progress?.state === "completed" ? reveal : start}
        />
      )}
    </section>
  );
}
