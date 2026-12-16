import type { ProviderImportProgress } from "@ai-sidekicks/contracts/provider/import";
import type { Unsubscribe } from "#shared/preload-api.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

/** A case drives the same delivery and refusal callbacks the service stream calls. */
export class DrivenProgressStream {
  #receive: ((message: ProviderImportProgress) => void) | undefined;
  #refused: ((refusal: ExtendedRefusal) => void) | undefined;
  #closeCount = 0;

  /** How often this subscription was released, to catch double releases. */
  public get closeCount(): number {
    return this.#closeCount;
  }

  /** Keep both listeners until their owner releases them. */
  public follow(
    receive: (message: ProviderImportProgress) => void,
    refused: (refusal: ExtendedRefusal) => void,
  ): Unsubscribe {
    this.#receive = receive;
    this.#refused = refused;
    return () => {
      this.#closeCount += 1;
      this.#receive = undefined;
      this.#refused = undefined;
    };
  }

  /** Deliver one frame. */
  public emit(message: ProviderImportProgress): void {
    this.#receive?.(message);
  }

  /** Report a failed stream opening. */
  public fail(failure: Error): void {
    this.#refused?.(coerceToRefusal(failure, "provider-import-progress"));
  }
}
