import { useState, type ReactNode } from "react";
import type { DaemonDataEraseResponse } from "@ai-sidekicks/contracts/daemon/data";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { eraseWarnings } from "#shared/daemon/erase.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { useDataExport } from "./hooks/useDataExport.js";
import { DeleteConfirm } from "#renderer/features/settings/components/DeleteConfirm.js";

/** The service answers before shutdown. Show every exception until the app starts fresh. */
export function EraseBlock(): ReactNode {
  const bridge = usePlatformBridge();
  const { isRunning, pending } = useDataExport();
  const exporting = isRunning || pending === "choosing";
  const [confirming, setConfirming] = useState(false);
  const [erasing, setErasing] = useState(false);
  const [failure, setFailure] = useState<Refusal>();
  const [result, setResult] = useState<DaemonDataEraseResponse>();

  async function erase(): Promise<void> {
    setConfirming(false);
    setErasing(true);
    try {
      setResult(await bridge.daemon.requestErase());
    } catch (error) {
      setFailure(coerceToRefusal(error, "erase", "erase-failed"));
      setErasing(false);
    }
  }

  return (
    <section className="meridian-settings-page__block">
      <PreferenceRow
        control={RUNTIME_CONTROLS.eraseAllData}
        controlElementId={undefined}
        changedFromDefault={undefined}
        descriptionLines={[
          "Removes everything this app keeps on this computer. Project folders stay.",
        ]}
        renderControl={(description) => (
          <button
            type="button"
            aria-describedby={description}
            className="meridian-settings-page__action meridian-action-button"
            disabled={confirming || erasing || exporting}
            onClick={() => {
              setFailure(undefined);
              setConfirming(true);
            }}
          >
            Erase all data
          </button>
        )}
      />
      {exporting && (
        <AnnouncedLine element="p" words="Finish or cancel the export first." politeness="polite" />
      )}
      {confirming && !exporting && (
        <DeleteConfirm
          words={
            "Erase everything this app keeps on this computer? Every session, file, sidekick, " +
            "workflow and account sign-in goes. Project folders stay. Backups you made before " +
            "keep their copy. This cannot be undone."
          }
          verb="Erase everything"
          onConfirm={() => void erase()}
          onCancel={() => setConfirming(false)}
        />
      )}
      {erasing && <AnnouncedLine element="p" words="Erasing data…" politeness="polite" />}
      {result &&
        eraseWarnings(result).map((words, index) => (
          <AnnouncedLine
            key={index}
            element="p"
            className="meridian-settings-page__state meridian-settings-page__state--failed"
            words={words}
            politeness="assertive"
          />
        ))}
      {failure && <InlineRefusal {...failure} />}
    </section>
  );
}
