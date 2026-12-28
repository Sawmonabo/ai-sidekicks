import { lstatSync, realpathSync, type BigIntStats } from "node:fs";
import { userInfo } from "node:os";
import path from "node:path";
import { DAEMON_DATA_FOLDER_NAME } from "@ai-sidekicks/contracts/daemon/data";

/** Protect profile and settings reads that precede the helper's native instance checks. */
export function privateServiceHome(
  home: string,
  isAbsoluteLocalPath: (home: string) => boolean,
): string {
  const normalized = path.normalize(home);
  if (
    !isAbsoluteLocalPath(home) ||
    home.split(/[/\\]/).includes("..") ||
    path.parse(normalized).root === normalized
  ) {
    throw new Error("A private background service needs an absolute local folder.");
  }
  if (readOwnedPath(home, "privateFolder") === undefined) {
    throw new Error("Choose an existing private folder for the background service.");
  }
  // The launcher can redirect HOME or USERPROFILE. Compare with the OS profile instead.
  const resolved = realpathSync.native(home);
  const accountData = path.join(userInfo().homedir, DAEMON_DATA_FOLDER_NAME);
  if (contains(resolved, accountData) || contains(accountData, resolved)) {
    throw new Error("The account's home and service data cannot be used as a private home.");
  }
  return home;
}

function contains(folder: string, candidate: string): boolean {
  const relative = path.relative(folder, candidate);
  return !path.isAbsolute(relative) && relative.split(path.sep)[0] !== "..";
}

/** Reject links and shared writes. On systems with user ids, also require the current owner. */
export function readOwnedPath(
  target: string,
  kind: "folder" | "privateFolder" | "privateFile" | "executable",
): BigIntStats | undefined {
  if (!path.isAbsolute(target)) throw new Error("An absolute path is required for app data.");
  const entry = lstatSync(target, { bigint: true, throwIfNoEntry: false });
  if (entry === undefined) return undefined;
  const user = process.getuid?.();
  const isPrivate = user === undefined || (entry.mode & 0o077n) === 0n;
  const isExpected =
    kind === "privateFile" || kind === "executable"
      ? entry.isFile() && entry.nlink === 1n
      : entry.isDirectory();
  if ((kind === "privateFolder" || kind === "privateFile") && !isPrivate)
    throw new Error(`The path ${target} must be private.`);
  if (kind === "executable" && user !== undefined && (entry.mode & 0o122n) !== 0o100n)
    throw new Error(`Cannot verify executable permissions for ${target}.`);
  if (!isExpected || (user !== undefined && entry.uid !== BigInt(user))) {
    throw new Error(`Cannot verify ownership of ${target}.`);
  }
  return entry;
}
