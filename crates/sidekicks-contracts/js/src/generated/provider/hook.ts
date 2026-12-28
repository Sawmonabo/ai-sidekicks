// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// The `provider.hook.call` method: a provider's hook answered through its driver.

import type { ProviderId } from "./id.js";

/** The longest hook event name a provider's hook command passes. */
export const PROVIDER_HOOK_EVENT_MAX_LEN = 64 as const;

/**
 * One hook call: the provider whose hook ran, the event its command line names, and the input
 * the provider wrote on the hook's standard input, in the provider's own shape.
 */
export interface ProviderHookCallParams {
  /**
   * The provider whose driver answers.
   */
  provider: ProviderId;
  /**
   * The hook event, in the provider's own word.
   */
  event: string;
  /**
   * The provider's hook input, read tolerant by its driver.
   */
  input: {
    [k: string]: unknown | undefined;
  };
}
/**
 * The driver's answer to one hook call: the text the provider reads on the hook's standard
 * output, empty where the call goes on.
 */
export interface ProviderHookCallResult {
  /**
   * What the hook prints.
   */
  output: string;
}

/** The methods of {@link PROVIDER_HOOK_METHOD_DESCRIPTORS}, each with its kind. */
export interface ProviderHookMethodDescriptors {
  readonly "provider.hook.call": {
    readonly method: "provider.hook.call";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link PROVIDER_HOOK_METHOD_DESCRIPTORS}. */
export interface ProviderHookMethodTypes {
  readonly "provider.hook.call": {
    readonly params: ProviderHookCallParams;
    readonly result: ProviderHookCallResult;
  };
}
/**
 * The `provider.hook.*` method, the one a connection a provider's hook opened may call beside
 * the ping.
 */
export const PROVIDER_HOOK_METHOD_DESCRIPTORS: ProviderHookMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "provider.hook.call": /* @__PURE__ */ Object.freeze({
      method: "provider.hook.call",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
