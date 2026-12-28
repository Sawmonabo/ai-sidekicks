// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// What a driver offers a client: its models and modes, the legs it may withhold, and the execution posture a run starts under.

import type { ProviderOutputSpeedLevel } from "./output-speed.js";

/**
 * A part of the product a provider serves from its own service and its driver may withhold. A
 * call to a withheld one is refused `provider.capability.unsupported` naming it as `leg`.
 */
export type ProviderLeg = "cloudTasks" | "dictation" | "voiceCall";
/**
 * How a run may touch the machine, tagged on `mode`, the permission level: `readonly` and
 * `yolo` carry no writable roots, so only `ask`, `reviewed` and `sandboxed` name the folders a
 * run may write.
 */
export type ExecutionPosture =
  | {
      mode: "readonly";
      /**
       * The credential deny list handed to the provider on every level.
       */
      credentialPolicyRef: string;
      /**
       * Always empty.
       *
       * @maxItems 0
       */
      writableRoots: [];
    }
  | {
      mode: "ask";
      /**
       * The credential deny list handed to the provider on every level.
       */
      credentialPolicyRef: string;
      /**
       * The folders a run may write.
       */
      writableRoots: string[];
    }
  | {
      mode: "reviewed";
      /**
       * The credential deny list handed to the provider on every level.
       */
      credentialPolicyRef: string;
      /**
       * The folders a run may write.
       */
      writableRoots: string[];
    }
  | {
      mode: "sandboxed";
      /**
       * The credential deny list handed to the provider on every level.
       */
      credentialPolicyRef: string;
      /**
       * The folders a run may write.
       */
      writableRoots: string[];
    }
  | {
      mode: "yolo";
      /**
       * The credential deny list handed to the provider on every level.
       */
      credentialPolicyRef: string;
      /**
       * Always empty.
       *
       * @maxItems 0
       */
      writableRoots: [];
    };

/**
 * One selectable model of one provider, normalized at the driver's boundary. A model's default
 * row and its larger-window row share the model's id, so a row is found by its id and its
 * `largerWindow` together.
 */
export interface ProviderModel {
  /**
   * The model's id.
   */
  id: string;
  /**
   * The model's name.
   */
  name: string;
  /**
   * What the model can do, in the provider's words.
   */
  capabilities: string[];
  /**
   * The provider's caution on the full-access row for this model.
   */
  yoloNote?: string;
  /**
   * The readable effort levels the installed build offers. Absent when none can be shown.
   */
  effortLevels?: string[];
  /**
   * A session effort command and its return choice, including when already active
   * on a model that no longer offers the command.
   */
  effortToggle?: ProviderEffortToggle;
  /**
   * Named levels this model offers on the selected account, including the standard reset.
   */
  outputSpeedLevels?: ProviderOutputSpeedLevel[];
  /**
   * A speed ID the driver accepts as a typed shortcut. Omit it from picker suggestions.
   */
  unlistedOutputSpeed?: string;
  /**
   * Whether this row is the model's larger window, offered beside its default row.
   */
  largerWindow: boolean;
  /**
   * Whether the provider's own catalog marks this model as the one a new session starts on, a
   * mark apart from the window; at most one row of a catalog is marked.
   */
  isDefault: boolean;
  /**
   * The window in tokens as the provider reports it; absent until a reading arrives.
   */
  contextWindow?: number;
}
/**
 * A provider's session-only effort toggle. Both directions use the normal effort operation.
 */
export interface ProviderEffortToggle {
  /**
   * The provider's model name for this operation. A picker id may be an alias.
   */
  model: string;
  /**
   * The effort to select when turning the command on.
   */
  level: string;
  /**
   * Whether the model can be offered when enabling the command.
   */
  canEnable: boolean;
  /**
   * When this model is current, the command requires confirmed recovery of ordinary usage.
   */
  requiresOrdinaryUsage: boolean;
  /**
   * Restore the previous effort for this mode if still listed. Otherwise use this
   * provider fallback. Keep the current selection when neither is available.
   */
  fallback?: string;
}
/**
 * One provider mode, including a temporarily unavailable choice and the provider's reason.
 */
export interface ProviderMode {
  /**
   * The mode's id.
   */
  id: string;
  /**
   * The mode's name.
   */
  name: string;
  /**
   * The provider's refusal when the level is visible but cannot currently be selected.
   */
  unavailableReason?: string;
}

export { validateExecutionPosture } from "../../checks/provider/driver/capabilities.js";
