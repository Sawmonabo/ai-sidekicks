import { readdir } from "node:fs/promises";
import { BACKUP_DEFAULT_FOLDER_NAME } from "@ai-sidekicks/contracts/daemon/backup";

import { isMissingPath } from "../missing-path.js";

/** Erase can leave the data folder in place to preserve earlier backups. */
export async function hasServiceData(dataFolder: string): Promise<boolean> {
  try {
    return (await readdir(dataFolder)).some((name) => name !== BACKUP_DEFAULT_FOLDER_NAME);
  } catch (error) {
    if (isMissingPath(error)) return false;
    throw error;
  }
}
