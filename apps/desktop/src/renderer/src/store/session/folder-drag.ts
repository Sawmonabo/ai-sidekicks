import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import { HeldValueKey } from "./held-values.js";
import type { SessionStore } from "./store.js";

interface FolderDrag {
  readonly path: string;
  readonly checkout: ReviewCheckout;
  readonly type: string;
}

const FOLDER = new HeldValueKey<{ active: FolderDrag | undefined }>();

/** Only the session that drew the folder knows the path. The browser carries a drag id. */
export function beginFolderDrag(
  session: SessionStore,
  checkout: ReviewCheckout,
  path: string,
  transfer: DataTransfer,
): () => void {
  const holder = folderIn(session);
  const drag = { path, checkout, type: "application/x-sidekicks-folder-" + crypto.randomUUID() };
  transfer.effectAllowed = "copy";
  transfer.setData(drag.type, "folder");
  holder.active = drag;
  return () => {
    if (holder.active === drag) holder.active = undefined;
  };
}

/** Dragover exposes the types but withholds the data. A foreign transfer has no local match. */
export function draggedFolder(
  session: SessionStore,
  transfer: DataTransfer,
): FolderDrag | undefined {
  const { active } = folderIn(session);
  return active && transfer.types.includes(active.type) ? active : undefined;
}

function folderIn(session: SessionStore): { active: FolderDrag | undefined } {
  return session.heldValues.valueOf(FOLDER, () => ({ active: undefined }));
}
