import { useCallback, useLayoutEffect, type ReactNode } from "react";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useGenerationLatch } from "#renderer/hooks/useGenerationLatch.js";
import { distributionRefusal, placedPath } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { placedFolderInput } from "#renderer/services/daemon/folder.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { PreferenceRow } from "../../components/PreferenceRow.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { PROJECT_CONTROLS } from "./controls.js";

/** The session picker asks this same question until a folder is chosen for one clone. */
export function CloneFolder(props: {
  readonly bridge: PlatformBridge;
  readonly preferences: MachineSettingsBinding;
  readonly projectCount: number;
}): ReactNode {
  const { bridge, preferences } = props;
  const picker = useFolderPicker(bridge, "preference");
  const chooser = useGenerationLatch();
  useLayoutEffect(() => () => chooser.supersede(bridge, "cloneFolder"), [bridge, chooser]);
  const clock = useClock();
  const { submit, pending, refusal } = useRowEdit();
  const saved = preferences.settings.cloneFolder;
  const { reply, retry } = useDaemonRead(
    useCallback(
      (signal: AbortSignal) => callDaemon(bridge, "project.clone.folder.read", {}, { signal }),
      [bridge],
    ),
    props.projectCount,
  );
  const folder =
    saved === null
      ? reply?.status === "served"
        ? placedPath(reply.value.folder, reply.value.place)
        : undefined
      : placedPath(saved.path, saved.place);
  const failedRead = saved === null && reply?.status === "refused" ? reply.refusal : undefined;
  const failure = refusal ?? failedRead;
  return (
    <>
      <PreferenceRow
        control={PROJECT_CONTROLS.clone}
        controlElementId={undefined}
        descriptionLines={[PROJECT_CONTROLS.clone.hint]}
        changedFromDefault={
          saved === null
            ? undefined
            : { defaultDescription: "Most recent project's parent by default" }
        }
        renderControl={() => (
          <div className="meridian-settings-projects__line">
            {folder !== undefined ? (
              <WireFigure value={folder} />
            ) : failedRead === undefined ? (
              <LoadingNotice clock={clock} placement="inline" title="Loading…" />
            ) : null}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={pending || preferences.isPending("cloneFolder")}
              onClick={() => {
                const connection = bridge.transportReconnect.connection;
                const choice = chooser.currentClaim(bridge, "cloneFolder");
                submit(picker.pick, (picked) => {
                  choice.settle(() => {
                    if (picked === null || connection !== bridge.transportReconnect.connection)
                      return;
                    preferences.choose("cloneFolder", placedFolderInput(picked));
                  });
                });
              }}
            >
              Change…
            </button>
          </div>
        )}
      />
      {failure === undefined ? null : (
        <FolderFailure
          isQuiet
          failure={failure}
          retry={failure === failedRead ? retry : undefined}
        />
      )}
    </>
  );
}

/** A missing distribution and a WSL 1 distribution require different remedies. */
export function FolderFailure({
  failure,
  retry,
  isQuiet,
}: {
  readonly isQuiet?: boolean;
  readonly failure: ExtendedRefusal;
  readonly retry?: (() => void) | undefined;
}): ReactNode {
  return (
    <>
      <InlineRefusal
        code={failure.code}
        detail={distributionRefusal(failure) ?? failure.detail}
        isQuiet={isQuiet}
        onTryAgain={retry}
        attempt={failure}
      />
      {failure.code === "repoMount.distributionNeedsWsl2" && failure.distro !== undefined ? (
        <WireFigure value={`wsl --set-version ${failure.distro} 2`} />
      ) : null}
    </>
  );
}
