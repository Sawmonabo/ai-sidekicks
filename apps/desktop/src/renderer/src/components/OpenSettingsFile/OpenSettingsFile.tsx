import { useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Open the provider's ignored file using the editor token issued with its notice. */
export function OpenSettingsFile({
  onOpen,
}: {
  readonly onOpen: () => ReturnType<PlatformBridge["native"]["openInEditor"]>;
}): React.JSX.Element {
  const [isOpening, setIsOpening] = useState(false);
  const [failure, setFailure] = useState<string>();
  async function openFile(): Promise<void> {
    setIsOpening(true);
    setFailure(undefined);
    try {
      await onOpen();
    } catch (error) {
      const refusal = coerceToRefusal(error, "settings", "file-not-opened");
      setFailure(refusedActWords("open the file", refusal));
    } finally {
      setIsOpening(false);
    }
  }
  return (
    <>
      {" · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={isOpening}
        onClick={() => void openFile()}
      >
        Open the file
      </button>
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
  );
}
