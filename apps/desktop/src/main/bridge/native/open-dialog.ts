// The platform's open dialog: what a person picks comes back to the page as tokens, and the paths
// stay in main. The handler checks the page's untrusted purpose before showing anything and takes
// the dialog it drives as an argument, so a test calls it.

import { stat } from "node:fs/promises";
import { basename } from "node:path";

import type { OpenDialogPurpose, OpenDialogResults, PickedFile } from "#shared/preload-api.js";
import type { FilePathPurpose, FilePathRefOwner, FilePathRefs } from "../file-path/refs.js";

/** The part of Electron's `dialog` the open dialog uses. */
export interface OpenDialogHost {
  showOpenDialog(options: {
    readonly properties: DialogProperties;
  }): Promise<{ readonly canceled: boolean; readonly filePaths: readonly string[] }>;
}

type DialogProperties = ("openFile" | "openDirectory" | "multiSelections")[];

/** What a person can pick and the only action that pick authorizes. */
const OPEN_DIALOG_CHOICES = {
  attachFiles: { properties: ["openFile", "multiSelections"], token: "attach" },
  importFile: { properties: ["openFile"], token: "import" },
  pickFolder: { properties: ["openDirectory"], token: "folder" },
} satisfies Record<OpenDialogPurpose, { properties: DialogProperties; token: FilePathPurpose }>;

/**
 * Show the open dialog for a purpose and answer what was picked as tokens: files with their
 * name and size for `attachFiles` (several) and `importFile` (one), or one folder with its name
 * (`null` on cancel) for `pickFolder`. Throws a `TypeError` for an unknown purpose.
 */
export async function showOpenDialog(
  host: OpenDialogHost,
  filePathRefs: FilePathRefs,
  owner: FilePathRefOwner,
  options: unknown,
): Promise<OpenDialogResults[OpenDialogPurpose]> {
  const { properties, token } = OPEN_DIALOG_CHOICES[openDialogPurpose(options)];
  const chosen = await host.showOpenDialog({ properties });
  if (chosen.canceled) {
    return token === "folder" ? null : { refs: [] };
  }
  if (token === "folder") {
    const [folder] = chosen.filePaths;
    return folder === undefined
      ? null
      : { ref: filePathRefs.mint(owner, token, folder), name: basename(folder) };
  }
  const refs: PickedFile[] = [];
  for (const path of chosen.filePaths) {
    const { size } = await stat(path);
    refs.push({
      ref: filePathRefs.mint(owner, token, path),
      name: basename(path),
      sizeBytes: size,
    });
  }
  return { refs };
}

function openDialogPurpose(options: unknown): OpenDialogPurpose {
  const purpose =
    typeof options === "object" && options !== null && "purpose" in options
      ? options.purpose
      : undefined;
  if (!isOpenDialogPurpose(purpose)) {
    const purposes = Object.keys(OPEN_DIALOG_CHOICES).join(", ");
    throw new TypeError(`An open dialog is asked for one of its purposes: ${purposes}.`);
  }
  return purpose;
}

function isOpenDialogPurpose(value: unknown): value is OpenDialogPurpose {
  return typeof value === "string" && Object.hasOwn(OPEN_DIALOG_CHOICES, value);
}
