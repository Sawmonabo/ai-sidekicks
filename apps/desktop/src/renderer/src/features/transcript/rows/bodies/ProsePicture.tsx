import { useContext } from "react";

import { ChatArtifacts } from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { StoredPicture } from "../../queue/components/MessageFiles.js";

/** Only the session's own recorded files can supply pixels. Never fetch an authored address. */
export function ProsePicture(props: {
  readonly address: string;
  readonly alt: string;
}): React.JSX.Element {
  const list = useContext(ChatArtifacts);
  const path = props.address.replace(/^\.\//u, "");
  if (list?.state.kind === "listed") {
    const entry = list.state.rows.find(
      (row) => row.kind === "file" && (row.path === path || row.manifest.id === path),
    );
    if (entry?.kind === "file") {
      const mediaType = entry.manifest.metadata["mediaType"];
      if (typeof mediaType === "string" && mediaType.startsWith("image/")) {
        return (
          <StoredPicture
            artifactId={entry.manifest.id}
            name={props.alt || entry.path}
            open={() => list.open(entry)}
          />
        );
      }
    }
  }
  return <span className="meridian-markdown__image-alt">{props.alt}</span>;
}
