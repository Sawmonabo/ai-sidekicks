import type { FilePathRef } from "#shared/preload-api.js";
import type { ExtendedRefusal } from "../refusal/extensions.js";

/**
 * A served reply, or the refusal standing in its place. Never both, never neither. A served reply
 * that offers paths to open carries main's token for each, keyed by the path, so `Open` hands
 * `native.openInEditor` the token and never the path.
 *
 * `status` is the discriminant rather than the presence of `value`, so a response
 * type that is legitimately `undefined`-shaped still narrows. A refusal keeps the registered
 * members the daemon sent with it, such as its listed `reason`.
 */
export type DaemonReply<TValue> =
  | {
      readonly status: "served";
      readonly value: TValue;
      readonly fileRefs?: Readonly<Record<string, FilePathRef>>;
    }
  | { readonly status: "refused"; readonly refusal: ExtendedRefusal };
