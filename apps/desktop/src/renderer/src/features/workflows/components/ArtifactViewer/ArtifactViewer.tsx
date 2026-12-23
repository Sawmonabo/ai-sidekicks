import { useState } from "react";

import type { WorkflowBinaryRef } from "@ai-sidekicks/contracts/workflow/definition/item";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ArtifactDialog } from "./ArtifactDialog.js";

/** Open the artifact behind a file named in a step or posted to a conversation. */
export function ArtifactViewer({
  file,
  children,
}: {
  readonly file: WorkflowBinaryRef;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const [isOpen, setOpen] = useState(false);
  const bridge = usePlatformBridge();
  return (
    <>
      <button type="button" className="meridian-link-button" onClick={() => setOpen(true)}>
        {children}
      </button>
      {isOpen ? (
        <ArtifactDialog
          bridge={bridge}
          artifactId={file.artifactId}
          label={file.fileName}
          onClose={() => setOpen(false)}
        />
      ) : null}
    </>
  );
}
