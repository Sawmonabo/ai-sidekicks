import "./FilesWritten.css";
import { useContext } from "react";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { ChatArtifacts } from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";

/** The chat's files stay together at the end of its history, one link per managed path. */
export function FilesWritten(): React.JSX.Element | null {
  const list = useContext(ChatArtifacts);
  if (list === undefined || list.state.kind === "loading") return null;
  if (list.state.kind === "failed") {
    return (
      <InlineRefusal
        code={list.state.refusal.code}
        detail="Couldn't load files"
        onTryAgain={list.refresh}
      />
    );
  }
  const files = list.state.rows.filter((row) => row.kind === "file");
  if (files.length === 0) return null;
  return (
    <details className="meridian-written" open>
      <summary>Files written · {formatCount(files.length)}</summary>
      <ul>
        {files.map((file) => (
          <li key={file.manifest.id}>
            <button type="button" onClick={() => list.open(file)}>
              <WireFigure value={file.path} hoverLabel={file.path} truncate />
            </button>
          </li>
        ))}
      </ul>
    </details>
  );
}
