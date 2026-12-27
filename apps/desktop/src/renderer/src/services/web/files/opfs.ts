// A download and the startup sweep share one directory and one lock per transfer.
const DIRECTORY = "sidekicks-downloads";

/** The lock for one transfer across all tabs. */
export const lockName = (name: string): string => DIRECTORY + "/" + name;

/** Open this origin’s private download directory. */
export async function folder(): Promise<FileSystemDirectoryHandle> {
  const root = await navigator.storage.getDirectory();
  return root.getDirectoryHandle(DIRECTORY, { create: true });
}

/** A missing file is already gone. Other storage failures reach the caller. */
export async function remove(directory: FileSystemDirectoryHandle, name: string): Promise<void> {
  try {
    await directory.removeEntry(name);
  } catch (error) {
    if (!(error instanceof DOMException && error.name === "NotFoundError")) throw error;
  }
}

// A file stays locked through the browser's handoff. A second tab cannot
// delete a live transfer or a disk-backed object URL another tab still holds.
export async function sweep(): Promise<void> {
  const directory = await folder();
  for await (const [name, entry] of directory.entries()) {
    if (entry.kind !== "file" || !/^[\da-f]{8}-(?:[\da-f]{4}-){3}[\da-f]{12}$/u.test(name))
      continue;
    await navigator.locks.request(lockName(name), { ifAvailable: true }, async (lock) => {
      if (lock) await remove(directory, name);
    });
  }
}
