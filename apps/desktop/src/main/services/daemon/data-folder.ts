import { unlinkSync, type BigIntStats } from "node:fs";
import path from "node:path";
import { DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME } from "@ai-sidekicks/contracts/daemon/data";
import { readOwnedPath } from "../../operating-system/ownership.js";

/** Only an empty, private completion record authorizes clearing this install's profile. */
export type EraseState = "missing" | "present" | BigIntStats;

/** Read once before startup opens any record a completed erase must clear. */
export function readEraseState(folder: string): EraseState {
  const data = readOwnedPath(folder, "folder");
  if (data === undefined) return "missing";
  const marker = readOwnedPath(
    path.join(folder, DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME),
    "privateFile",
  );
  if (marker === undefined) return "present";
  if (marker.size !== 0n || marker.uid !== data.uid) {
    throw new Error("The service's erase record is invalid.");
  }
  return marker;
}

/** Clear only the erase we completed. A newer record must survive for the next launch. */
export function acknowledgeErase(folder: string, expected: BigIntStats): void {
  const current = readEraseState(folder);
  if (
    typeof current === "string" ||
    current.dev !== expected.dev ||
    current.ino !== expected.ino ||
    current.ctimeNs !== expected.ctimeNs
  ) {
    throw new Error("The service's erase record changed during cleanup.");
  }
  unlinkSync(path.join(folder, DAEMON_ERASE_DESKTOP_LOGS_FILE_NAME));
}
