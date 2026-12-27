import { createContext, useContext, useId, useLayoutEffect } from "react";
import type { PlatformBridge } from "../../platform/bridge.js";
import { desktopFolder, pickFolder, type FolderSelection, type ListedFolder } from "../folder.js";

export type FolderPurpose = "attach" | "clone" | "path" | "preference";

/** The current window and trigger own the choice until it settles or the trigger leaves. */
export interface FolderRequest {
  readonly owner: string;
  readonly purpose: FolderPurpose;
  readonly finish: (folder: ListedFolder | null) => void;
}

export interface FolderChooser {
  readonly request: FolderRequest | undefined;
  readonly begin: (owner: string, purpose: FolderPurpose) => Promise<ListedFolder | null>;
  readonly cancel: (owner: string) => void;
}

export const FolderPickerContext = createContext<FolderChooser | undefined>(undefined);

/** A selected folder belongs to the running service's computer. Only desktop has main-process refs. */
export function useFolderPicker(bridge: PlatformBridge, purpose: FolderPurpose = "path") {
  const owner = useId();
  const chooser = useContext(FolderPickerContext);
  const cancel = chooser?.cancel;
  useLayoutEffect(() => () => cancel?.(owner), [cancel, owner]);
  async function choose(): Promise<FolderSelection | null> {
    if (!bridge.remote) return desktopFolder(bridge);
    if (!chooser) throw new Error("The folder chooser is unavailable.");
    return chooser.begin(owner, purpose);
  }
  return {
    request: chooser?.request?.owner === owner ? chooser.request : undefined,
    choose,
    pick: () => pickFolder(choose),
  };
}
