import type { ProjectId, ProjectListEntry } from "@ai-sidekicks/contracts/project";
import type { PlacedPath } from "@ai-sidekicks/contracts/place";
import type { ExecutionMode, RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionRequestHead } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { PickedFolder } from "#shared/preload-api.js";
import { normalizeWireRejection } from "#renderer/lib/wire/rejection.js";
import { projectFolderLabel, projectLists } from "#renderer/store/projects/list.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { projectListFeedFor } from "./project-list.js";
import { callDaemon, type DaemonReply } from "./reply.js";
import { heldIdAsWireId } from "./wire/identifiers.js";

/** A choice in the recent projects list, or a mount read before the project feed catches up. */
export type ProjectFolder = Pick<
  ProjectListEntry,
  "projectId" | "name" | "folderPath" | "vcsType" | "place"
>;

/** A draft's project. Without a required checkout the machine's default applies. */
export interface ProjectDestination {
  readonly projectId: ProjectId;
  readonly name: string;
  readonly groupId?: SessionGroupId;
  readonly executionMode?: ExecutionMode;
  readonly requestHead?: SessionRequestHead;
}

/** A confirmed folder can repair this project, open another project or belong to a chat. */
export type FolderDestination =
  | { readonly kind: "moved" }
  | { readonly kind: "session"; readonly sessionId: SessionId }
  | ({ readonly kind: "project" } & ProjectDestination);

/** Desktop paths stay in main. A remote choice is a path the machine itself listed. */
export type FolderSelection = PickedFolder | ListedFolder;

export interface ListedFolder extends PlacedPath {
  readonly name: string;
}

/** Cancel is a successful choice of nothing. */
export async function pickFolder<T extends FolderSelection>(
  choose: () => Promise<T | null>,
): Promise<DaemonReply<T | null>> {
  try {
    const value = await choose();
    return { status: "served", value };
  } catch (error) {
    return { status: "refused", refusal: normalizeWireRejection("folder-chooser", error) };
  }
}

/** Only desktop callers have file tokens. No local token is minted from a remote path. */
export function desktopFolder(bridge: PlatformBridge): Promise<PickedFolder | null> {
  const show = bridge.native.showOpenDialog;
  if (!show) return Promise.reject(new Error("The desktop folder chooser is unavailable."));
  return show({ purpose: "pickFolder" });
}

/** A folder field takes the returned native path or a token main redeems for one. */
export function folderPathInput(folder: FolderSelection): string {
  return "ref" in folder ? folder.ref : folder.path;
}

/** A place travels with a Linux path when the receiving method accepts both. */
export function placedFolderInput(folder: FolderSelection): PlacedPath {
  return "ref" in folder
    ? { path: folder.ref }
    : { path: folder.path, ...(folder.place ? { place: folder.place } : {}) };
}

/** A plain folder always runs in place, even when new sessions normally create worktrees. */
export function projectDestinationOf(project: ProjectFolder): ProjectDestination {
  return {
    projectId: project.projectId,
    name: projectFolderLabel(project),
    ...(project.vcsType === "none" ? { executionMode: "boundRoot" } : {}),
  };
}

/**
 * Open a confirmed chooser result. A different repository becomes its own project and leaves
 * the lost one alone. The same confirmation covers that attachment.
 */
export async function openPickedFolder(
  bridge: PlatformBridge,
  folder: FolderSelection,
  lostMountId?: string,
): Promise<DaemonReply<FolderDestination>> {
  const { path: localPath, ...place } = placedFolderInput(folder);
  const target = { localPath, ...place };
  if (lostMountId !== undefined) {
    const move = await callDaemon(bridge, "repoMount.move", {
      repoMountId: heldIdAsWireId<RepoMountId>(lostMountId),
      ...target,
    });
    if (move.status === "served") {
      return { status: "served", value: { kind: "moved" } };
    }
    if (move.refusal.code !== "repoMount.repositoryDiffers") {
      return resolveFolder(bridge, folder, move);
    }
  }
  return resolveFolder(bridge, folder, await callDaemon(bridge, "repoMount.attach", target));
}

// The project stream and the attach reply can arrive in either order. Read just this mount
// when its project has not arrived yet or the folder belongs to a chat.
async function resolveFolder(
  bridge: PlatformBridge,
  folder: FolderSelection,
  reply: DaemonReply<{ readonly repoMountId: RepoMountId }>,
): Promise<DaemonReply<FolderDestination>> {
  const projects = projectLists.stateOf(projectListFeedFor(bridge));
  const listed = projects.status === "served" ? projects.projects : [];
  let repoMountId: RepoMountId;
  if (reply.status === "refused") {
    const { code, holder } = reply.refusal;
    if (code !== "repoMount.alreadyAttached" || holder?.repoMountId === undefined) {
      return reply;
    }
    repoMountId = heldIdAsWireId<RepoMountId>(holder.repoMountId);
  } else {
    repoMountId = reply.value.repoMountId;
  }
  const listedProject = listed.find((entry) => entry.repoMountId === repoMountId);
  if (listedProject !== undefined) {
    return { status: "served", value: { kind: "project", ...projectDestinationOf(listedProject) } };
  }
  const mount = await callDaemon(bridge, "repoMount.read", { repoMountId });
  if (mount.status === "refused") {
    return mount;
  }
  const { origin, displayName, canonicalRoot, vcsType } = mount.value;
  if (origin.kind === "managed") {
    return { status: "served", value: { kind: "session", sessionId: origin.sessionId } };
  }
  const project = projectDestinationOf({
    projectId: origin.projectId,
    name: displayName ?? folder.name,
    folderPath: canonicalRoot,
    vcsType,
    ...(mount.value.place === undefined ? {} : { place: mount.value.place }),
  });
  return { status: "served", value: { kind: "project", ...project } };
}
