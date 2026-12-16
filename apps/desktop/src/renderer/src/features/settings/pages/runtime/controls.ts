import type { SettingsControl } from "../../types.js";

/** The rows the Runtime page draws that search finds, in the order the page draws them. */
export const RUNTIME_CONTROLS: Readonly<
  Record<"state" | "workflowPort" | "foldersThisMachineCanReach", SettingsControl>
> = {
  state: { id: "state", label: "State" },
  workflowPort: { id: "workflow-port", label: "Port workflows listen on" },
  foldersThisMachineCanReach: {
    id: "folders-this-machine-can-reach",
    label: "Folders this computer can reach",
  },
};
