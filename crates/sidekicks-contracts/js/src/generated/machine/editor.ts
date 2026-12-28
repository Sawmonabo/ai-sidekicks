// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The selected computer's editor choices.

import type { EmptyPayload } from "../method-descriptor.js";

/**
 * A catalog entry. The location of an installed editor stays in the desktop process.
 */
export interface EditorEntry {
  /**
   * The value saved in the machine's editor setting.
   */
  id: string;
  /**
   * The name shown in the picker.
   */
  label: string;
  /**
   * Whether this machine has the editor.
   */
  installed: boolean;
}
/**
 * The desktop's catalog in picker order, including absent editors.
 */
export interface MachineEditorListResponse {
  /**
   * Each editor appears once.
   */
  editors: EditorEntry[];
}

/** The methods of {@link MACHINE_EDITOR_METHOD_DESCRIPTORS}, each with its kind. */
export interface MachineEditorMethodDescriptors {
  readonly "machine.editor.list": {
    readonly method: "machine.editor.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link MACHINE_EDITOR_METHOD_DESCRIPTORS}. */
export interface MachineEditorMethodTypes {
  readonly "machine.editor.list": {
    readonly params: EmptyPayload;
    readonly result: MachineEditorListResponse;
  };
}
/** The console asks the service, which asks its current desktop host. */
export const MACHINE_EDITOR_METHOD_DESCRIPTORS: MachineEditorMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "machine.editor.list": /* @__PURE__ */ Object.freeze({
      method: "machine.editor.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
