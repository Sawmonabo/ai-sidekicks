// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The provider's own report of its accelerated-output state on one binding.

/**
 * Roles of the named levels in a model's output speed control.
 */
export type OutputSpeedKind = "standard" | "fast" | "other";

/**
 * The provider's own report of its accelerated-output state, held for the binding's life from the
 * first declaration the provider makes; absent until then and never stored.
 */
export interface ProviderOutputSpeedState {
  /**
   * The provider's level as sent; a level the driver does not list is kept, not coerced.
   */
  declared: string;
  /**
   * A known speed represented by a provider state, even without selectable model tiers.
   */
  effective?: ProviderOutputSpeedLevel;
  /**
   * The provider's own explanation, where it gave one.
   */
  reason?: string;
}
/**
 * A named output speed from a request, a catalog row or a provider declaration.
 */
export interface ProviderOutputSpeedLevel {
  /**
   * The exact provider value.
   */
  id: string;
  /**
   * The provider's display name, or the ID if no name was reported.
   */
  name: string;
  /**
   * Which shortcut, if any, selects this level.
   */
  kind: OutputSpeedKind;
}

export {
  validateOutputSpeedKind,
  validateProviderOutputSpeedLevel,
  validateProviderOutputSpeedState,
} from "../../checks/provider/driver/output-speed.js";
