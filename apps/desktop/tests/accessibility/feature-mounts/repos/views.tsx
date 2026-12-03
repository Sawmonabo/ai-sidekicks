// Mount the Review pane and the transcript's inline diff over the same parsed change set.

import { DiffPane } from "#renderer/features/repos/diff/components/DiffPane.js";
import { AlignmentWorkerProvider } from "#renderer/features/repos/index.js";
import { DiffCardWithOpenState } from "#renderer/features/repos/diff/components/InlineDiffCard.test-support.js";
import { paneContext } from "#test/helpers/pane-context.js";
import { HEALTHY_WORKSPACE_ID } from "#renderer/features/repos/mounts/repo-mounts.test-support.js";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { renderSettled } from "#test/helpers/app/harness.js";
import { extendedHeaderChangeSet, scenarioBridgeAndStore } from "./fixtures.js";
import { requireLabeledRegion, type MountedView } from "../queries.js";

/** The diff pane over a parsed change set: compared states, file list, rows. */
export async function mountDiffPane(): Promise<MountedView> {
  const { bridge, clock, sessionStore } = scenarioBridgeAndStore();
  const { container } = await renderSettled(
    // The provider carries the clock the row window schedules its scroll writes on.
    <PlatformBridgeProvider bridge={bridge} clock={clock}>
      <AlignmentWorkerProvider>
        <DiffPane
          context={paneContext(
            // The session's own workspace, named from the mounts fixture so the subject the audit
            // reads and the workspace the list states cannot drift.
            { kind: "diff", entity: { kind: "workspace", id: HEALTHY_WORKSPACE_ID } },
            { paneId: "pane-diff", bridge, sessionStore },
          )}
          diff={extendedHeaderChangeSet()}
        />
      </AlignmentWorkerProvider>
    </PlatformBridgeProvider>,
  );
  // Anchored at the kind: the chrome names the pane by its trail, so the full name carries the
  // session id and workspace, both stated by the fixture.
  return { element: requireLabeledRegion(container, /Review$/u), bridge };
}

/**
 * The transcript's inline diff over the same change set, in a scrolling flow: each file's rows
 * on the flow's tinted washes, its one gutter and sign cell, and the header-only file's note.
 */
export async function mountInlineDiffCard(): Promise<MountedView> {
  const { bridge, clock } = scenarioBridgeAndStore();
  const { container } = await renderSettled(
    <PlatformBridgeProvider bridge={bridge} clock={clock}>
      <AlignmentWorkerProvider>
        <div style={{ blockSize: INLINE_DIFF_FLOW_HEIGHT_PX, overflowY: "auto" }}>
          <DiffCardWithOpenState
            card={{
              kind: "diff",
              runId: "run-inline-diff",
              diffArtifactId: "diff-artifact-inline",
              artifactManifestId: "artifact-manifest-inline",
            }}
            diff={extendedHeaderChangeSet()}
            isCardMounted
          />
        </div>
      </AlignmentWorkerProvider>
    </PlatformBridgeProvider>,
  );
  const card = container.querySelector<HTMLElement>(".meridian-diff-card");
  if (card?.querySelector(".meridian-diff-block") == null) {
    throw new Error("the inline diff drew no block");
  }
  return { element: card, bridge };
}

/** The flow's visible height the inline diff is cut against, a laptop screen's conversation. */
const INLINE_DIFF_FLOW_HEIGHT_PX = 720;
