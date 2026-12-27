// The progress half of a provider import, as a reading.
//
// `session.import.start` is a write that settles once with an import id; `session.import.subscribe`
// is a stream, which can be open and silent, open and speaking, or refused. The two are held
// apart. What the stream carries, and why it is keyed by provider, is in the contract's
// `provider/import.ts`. Nothing is computed from the messages: the counts and the outcome
// are the service's own words.

import type {
  ProviderImportProgress,
  SessionImportRequest,
  SessionImportStopRequest,
} from "@ai-sidekicks/contracts/provider/import";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";

import type { Unsubscribe } from "#shared/preload-api.js";

/** Follow a provider's import until the view releases its subscription. */
export type ImportProgressSubscribeCall = (
  request: SessionImportRequest,
  receive: (progress: ProviderImportProgress) => void,
  onRefusal: (refusal: ExtendedRefusal | undefined, standing?: RetryStanding) => void,
) => Unsubscribe;

/** The call that stops one running import; its stopped outcome arrives on the stream. */
export type ImportStopCall = (request: SessionImportStopRequest) => Promise<void>;

/**
 * Where one provider's import stream has got to. `newest` is the last message any opening of the
 * stream delivered, so a stream opened again still knows how the last import it heard of stood
 * until it speaks. `replayed` is the first message this opening delivered: the provider's last
 * outcome, or the import already running, which was true before the screen looked. `failed` is a
 * subscription or a stream that rejected, carrying the service's own words.
 */
export type ImportProgressReading =
  | {
      readonly status: "open";
      readonly newest: ProviderImportProgress | undefined;
      readonly replayed: ProviderImportProgress | undefined;
    }
  | {
      readonly status: "failed";
      readonly refusal: ExtendedRefusal;
      readonly retrying: boolean;
      readonly newest: ProviderImportProgress | undefined;
    };
