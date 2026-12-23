import { lstatSync, type BigIntStats } from "node:fs";
import { isAbsolute } from "node:path";

/** Reject links and shared files. On systems with user ids, also require the current owner. */
export function readOwnedPath(
  target: string,
  kind: "folder" | "privateFile",
): BigIntStats | undefined {
  if (!isAbsolute(target)) throw new Error("An absolute path is required to clear app data.");
  const entry = lstatSync(target, { bigint: true, throwIfNoEntry: false });
  if (entry === undefined) return undefined;
  const user = process.getuid?.();
  const isPrivate = user === undefined || (entry.mode & 0o077n) === 0n;
  const isExpected =
    kind === "folder" ? entry.isDirectory() : entry.isFile() && entry.nlink === 1n && isPrivate;
  if (!isExpected || (user !== undefined && entry.uid !== BigInt(user))) {
    throw new Error(`Cannot verify that this app can clear ${target}.`);
  }
  return entry;
}
