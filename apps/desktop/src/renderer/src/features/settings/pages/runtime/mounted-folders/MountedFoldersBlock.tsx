import { useContext, useEffect, useState, type ReactNode } from "react";

import { WORKTREE_COPY_STREAM } from "#shared/daemon/streams.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { ProjectListStatus } from "#renderer/features/settings/components/ProjectListStatus.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { useSettingsProjects } from "#renderer/features/settings/hooks/useSettingsProjects.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { useRemovedWorktrees } from "#renderer/services/daemon/hooks/useRemovedWorktrees.js";
import { useLatestFrame } from "#renderer/services/daemon/hooks/useLatestFrame.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { readFolderInventory } from "./inventory.js";
import { MountedFolderList } from "./MountedFolderList.js";

const ALL_PROJECTS = {};

/** Runtime lists every mounted folder and kept copy, even with no session open in this window. */
export function MountedFoldersBlock({
  context,
}: {
  readonly context: SettingsPageContext;
}): ReactNode {
  const { bridge } = context;
  const visible = useContext(ReadVisibilityContext);
  const clock = useClock();
  const { projects, sessionDirectory } = useSettingsProjects(bridge);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    context.retainedSessionId,
    () => readFolderInventory(context, clock),
  );
  const removed = useRemovedWorktrees(bridge);
  const progress = useLatestFrame(bridge, WORKTREE_COPY_STREAM, ALL_PROJECTS);
  const copies = progress.reply?.status === "served" ? progress.reply.value.copies : [];
  const [receipt, setReceipt] = useState<string>();
  const entries = projects.state.status === "served" ? projects.state.projects : [];
  const holdings = JSON.stringify(
    entries.map(({ repoMountId, activeRunsDigest, sessionCount, folderPath }) => [
      repoMountId,
      activeRunsDigest,
      sessionCount,
      folderPath,
    ]),
  );
  const sessions =
    sessionDirectory.status === "served" ? sessionDirectory.sessions.length : undefined;
  const refreshRemoved = removed.refresh;
  useEffect(() => {
    if (!visible) return;
    read.refresh("terminal-event");
    refreshRemoved();
  }, [read, refreshRemoved, holdings, sessions, copies.length, visible]);
  const refresh = (message?: string): void => {
    setReceipt(message);
    read.refresh("user-request");
    refreshRemoved();
  };
  const control = RUNTIME_CONTROLS.foldersThisMachineCanReach;
  return (
    <section
      className="meridian-settings-page__block"
      aria-label={control.label}
      {...settingsControlAnchor(control)}
    >
      <h3 className="meridian-settings-page__section-head">{control.label}</h3>
      <p className="meridian-settings-page__row-description">
        A project's folder can be removed while no sidekick is running anywhere in the project, and
        a worktree while none is running in it.
      </p>
      <ProjectListStatus projects={projects} clock={clock} />
      {state.kind === "not-loaded" ? (
        <LoadingNotice clock={clock} placement="inline" title="Loading…" />
      ) : state.kind === "failed" ? (
        <InlineRefusal
          isQuiet
          code={state.refusal.code}
          detail="Couldn't load folders"
          onTryAgain={state.retryStanding === "spent" ? () => refresh() : undefined}
        />
      ) : state.value.mounts.length === 0 ? (
        <p className="meridian-settings-page__aside">No folders are mounted.</p>
      ) : null}
      <MountedFolderList
        bridge={bridge}
        inventory={state.kind === "loaded" ? state.value : undefined}
        canRetrySize={removed.state.kind === "loaded" && removed.state.retryStanding === "spent"}
        canRetryStatus={state.kind === "loaded" && state.retryStanding === "spent"}
        projects={entries}
        sessionDirectory={sessionDirectory}
        removed={removed.state.kind === "loaded" ? removed.state.value : []}
        copies={copies}
        refresh={refresh}
      />
      {removed.state.kind === "failed" ? (
        <InlineRefusal
          isQuiet
          code={removed.state.refusal.code}
          detail="Couldn't load kept worktrees"
          onTryAgain={removed.state.retryStanding === "spent" ? refreshRemoved : undefined}
        />
      ) : null}
      {progress.reply?.status === "refused" ? (
        <InlineRefusal
          isQuiet
          code={progress.reply.refusal.code}
          detail="Couldn't follow worktree copies"
          onTryAgain={progress.retry}
        />
      ) : null}
      {receipt === undefined ? null : (
        <AnnouncedLine element="span" words={receipt} politeness="polite" />
      )}
    </section>
  );
}
