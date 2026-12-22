import "./MountedFolderList.css";

import type { ReactNode } from "react";
import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { WorktreeCopy } from "@ai-sidekicks/contracts/worktree/copy-progress";
import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { ProjectRemoval } from "#renderer/features/settings/components/ProjectRemoval.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import type { FolderInventory } from "./inventory.js";
import { MountedFolderRow, WorktreeRemoval } from "./MountedFolderRow.js";
import { KeptWorktreeRow } from "./KeptWorktreeRow.js";

/** Put each project's kept copies after its live trees. Detached copies stay reachable too. */
export function MountedFolderList(props: {
  readonly bridge: PlatformBridge;
  readonly projects: readonly ProjectListEntry[];
  readonly sessionDirectory: SessionDirectoryState;
  readonly inventory: FolderInventory | undefined;
  readonly canRetryStatus: boolean;
  readonly canRetrySize: boolean;
  readonly removed: readonly RemovedWorktree[];
  readonly copies: readonly WorktreeCopy[];
  readonly refresh: (message?: string) => void;
}): ReactNode {
  const { bridge, projects, sessionDirectory, inventory, removed, copies, refresh } = props;
  const byMount = new Map(projects.map((project) => [project.repoMountId, project]));
  const byProject = Map.groupBy(inventory?.mounts ?? [], ({ origin }) =>
    origin.kind === "managed" ? undefined : origin.projectId,
  );
  const kept = Map.groupBy(removed, (copy) => copy.projectId);
  const copying = new Map(
    copies.map((copy) => [
      copy.kind === "removing" ? copy.worktreeId : copy.removedWorktreeId,
      copy,
    ]),
  );
  const renderCopy = (tree: RemovedWorktree): ReactNode => {
    const progress = copying.get(tree.removedWorktreeId);
    return (
      <li key={tree.removedWorktreeId} className="meridian-mount-list__child">
        <div hidden={progress !== undefined}>
          <KeptWorktreeRow
            bridge={bridge}
            tree={tree}
            refresh={refresh}
            canRetrySize={props.canRetrySize}
          />
        </div>
        {progress === undefined ? null : copyWords(progress)}
      </li>
    );
  };
  const rows: ReactNode[] = [];
  for (const [projectId, mounts] of byProject) {
    const status = projectId === undefined ? undefined : inventory?.statuses.get(projectId);
    const trees = status?.status === "served" ? status.value.worktrees : [];
    for (const mount of mounts) {
      const { origin } = mount;
      if (origin.kind === "worktree") {
        const progress = copying.get(origin.worktreeId);
        const record = trees.find(
          (tree) => tree.madeBy === "app" && tree.worktreeId === origin.worktreeId,
        );
        rows.push(
          <li key={origin.worktreeId} className="meridian-mount-list__child">
            <div hidden={progress !== undefined}>
              <MountedFolderRow mount={mount}>
                {record?.madeBy === "app" ? (
                  <WorktreeRemoval
                    bridge={bridge}
                    tree={record}
                    sessionDirectory={sessionDirectory}
                    refresh={refresh}
                  />
                ) : null}
              </MountedFolderRow>
            </div>
            {progress === undefined ? null : copyWords(progress)}
          </li>,
        );
      } else {
        const project = origin.kind === "attached" ? byMount.get(origin.repoMountId) : undefined;
        rows.push(
          <li key={origin.repoMountId} className="meridian-mount-list__item">
            <MountedFolderRow mount={mount}>
              {project === undefined ? null : (
                <ProjectRemoval
                  bridge={bridge}
                  project={project}
                  sessionDirectory={sessionDirectory}
                  label="Remove"
                  onRemoved={() => refresh()}
                />
              )}
            </MountedFolderRow>
          </li>,
        );
      }
    }
    if (status?.status === "refused") {
      rows.push(
        <li key={projectId} className="meridian-mount-list__child">
          <InlineRefusal
            isQuiet
            code={status.refusal.code}
            detail="Couldn't load worktrees"
            onTryAgain={props.canRetryStatus ? () => refresh() : undefined}
          />
        </li>,
      );
    }
    if (projectId !== undefined) {
      rows.push(...(kept.get(projectId) ?? []).map(renderCopy));
      kept.delete(projectId);
    }
  }
  for (const orphaned of kept.values()) rows.push(...orphaned.map(renderCopy));
  return rows.length === 0 ? null : <ul className="meridian-mount-list">{rows}</ul>;
}

function copyWords(copy: WorktreeCopy): string {
  const label = copy.kind === "removing" ? `Removing ${copy.name}` : `Putting ${copy.name} back`;
  const copied = formatByteQuantity(copy.copiedBytes).text;
  return `${label} · ${copied} of ${formatByteQuantity(copy.totalBytes).text}`;
}
