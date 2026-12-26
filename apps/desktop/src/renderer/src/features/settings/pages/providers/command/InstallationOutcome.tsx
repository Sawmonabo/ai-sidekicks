import type { ReactNode } from "react";
import type {
  ProviderInstallProgress,
  ProviderInstallUpdateProgress,
} from "@ai-sidekicks/contracts/provider/install";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { joinFigureSentence, type FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** Show the last result in its place and leave replayed outcomes to browsing. */
export function InstallationOutcome({
  name,
  result,
  isReplay,
  showCommand,
}: {
  readonly name: string;
  readonly showCommand: boolean;
  readonly result: ProviderInstallProgress | ProviderInstallUpdateProgress;
  readonly isReplay: boolean | undefined;
}): ReactNode {
  const parts = outcomeWords(name, result);
  const failed = "reason" in result;
  useAnnounceWhenChanged(parts && joinFigureSentence(parts), failed ? "assertive" : "polite", {
    isStanding: isReplay,
    attempt: result,
  });
  if (!parts) return null;
  return (
    <div className="meridian-form__settlement">
      <div className="meridian-provider-command__result" data-state={result.state}>
        <FigureSentence parts={parts} />
      </div>
      {showCommand && "command" in result && result.command !== undefined && (
        <ManualCommand command={result.command} />
      )}
    </div>
  );
}

function outcomeWords(
  name: string,
  result: ProviderInstallProgress | ProviderInstallUpdateProgress,
): readonly FigureSentencePart[] | undefined {
  switch (result.state) {
    case "cleared":
    case "installed":
    case "running":
      return undefined;
    case "updated":
      return ["Updated · ", { wire: result.fromVersion }, " → ", { wire: result.toVersion }];
    case "current":
      return ["Up to date · ", { wire: result.version }];
    case "failed":
      return [`${name} did not install: `, { wire: result.reason }];
    case "notUpdated":
      if (result.isUnconfirmed) {
        return [`Couldn't confirm the ${name} update. `, { wire: result.reason }];
      }
      return [`${name} did not update: `, { wire: result.reason }];
    case "needsAdministrator":
      return ["This update needs an administrator."];
  }
}

function ManualCommand({ command }: { readonly command: string }): ReactNode {
  const clipboardCopy = useClipboardCopy({ text: command });
  return (
    <div className="meridian-provider-command__manual">
      <WireFigure value={command} />
      <CopyButton label="Copy command" clipboardCopy={clipboardCopy} look="action" />
    </div>
  );
}
