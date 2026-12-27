// Every provider's section as the background service lists it, one store per app. Its list
// replaces what is held, and each section it delivers after that replaces the one provider it
// names. The feed folds changes that arrived during a list read into its answer. A lost feed
// is a failed read, since an empty list would say there are no providers.

import type { WslPlace } from "@ai-sidekicks/contracts/place";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

import type { Unsubscribe } from "#shared/preload-api.js";
import type { RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

import { SharedFeed, type Feed, type FeedFold } from "../shared-feed.js";

/**
 * What the app knows of the providers at one moment: `reading` until the list arrives, the
 * sections in the service's order once it has, or `failed` when the list could not be read.
 */
export type ProviderSectionsState =
  | { readonly status: "reading"; readonly last?: ServedProviders }
  | ServedProviders
  | ({ readonly status: "failed"; readonly last?: ServedProviders } & FailedProviders);

/**
 * One delivery on the provider feed: the whole list, one provider's whole section as it now
 * stands, or word that the feed could not be read and nothing it holds is to be trusted.
 */
export type ProviderSectionsFrame =
  | { readonly kind: "paused" }
  | { readonly kind: "opening" }
  | ({ readonly kind: "list"; readonly sections: readonly ProviderSection[] } & ProviderPlaces)
  | ({ readonly kind: "section"; readonly section: ProviderSection } & ProviderPlaces)
  | ({ readonly kind: "lost" } & FailedProviders);

/** Open the service's provider feed, handing each frame on, until the handle releases it. */
export type ProviderSectionsFeed = Feed<ProviderSectionsFrame>;

/** The providers' sections read from one feed, shared by every reader while any reads. */
export class ProviderSectionsStore extends SharedFeed<
  ProviderSectionsFrame,
  ProviderSectionsState
> {
  public constructor(feed: ProviderSectionsFeed) {
    super(feed, PROVIDER_SECTIONS_FOLD);
  }

  /**
   * Join the feed's own retries. Only a press after they are spent opens a new feed.
   * A boundary redraw must never race a read or start another round of retries.
   */
  public readAgain(
    onStanding: (standing: RetryStanding | undefined) => void,
    automatic: boolean,
  ): Unsubscribe {
    if (!automatic && this.state.status === "failed" && this.state.retryStanding === "spent")
      this.reread();
    const report = () =>
      onStanding(this.state.status === "failed" ? this.state.retryStanding : undefined);
    const release = this.watch(report);
    report();
    return release;
  }
}

interface FailedProviders {
  readonly refusal: Refusal;
  readonly retryStanding: RetryStanding;
}

interface ServedProviders extends ProviderPlaces {
  readonly status: "served";
  readonly sections: readonly ProviderSection[];
}

interface ProviderPlaces {
  readonly stoppedDistributions?: readonly WslPlace[];
}

/** The state after one frame. */
function stateAfter(
  state: ProviderSectionsState,
  frame: ProviderSectionsFrame,
): ProviderSectionsState {
  // A press in another window can reopen the same feed. Leave the refusal in place
  // and withdraw every retry action until the list or the subscription answers.
  if (frame.kind === "opening") {
    return state.status === "failed" && state.retryStanding === "spent"
      ? { ...state, retryStanding: "retrying" }
      : state;
  }
  if (frame.kind === "paused" || frame.kind === "lost") {
    // A mounted editor can still name its bindings while the next service starts.
    const last = state.status === "served" ? state : state.last;
    if (frame.kind === "paused") return { status: "reading", ...(last && { last }) };
    return {
      status: "failed",
      refusal: frame.refusal,
      retryStanding: frame.retryStanding,
      ...(last && { last }),
    };
  }
  const places =
    frame.stoppedDistributions === undefined
      ? {}
      : { stoppedDistributions: frame.stoppedDistributions };
  switch (frame.kind) {
    case "list":
      return { status: "served", sections: frame.sections, ...places };
    case "section":
      return state.status === "served"
        ? { status: "served", sections: withSection(state.sections, frame.section), ...places }
        : state;
  }
}

/** Reading until the list arrives, then each frame as `stateAfter` moves it. */
const PROVIDER_SECTIONS_FOLD: FeedFold<ProviderSectionsFrame, ProviderSectionsState> = {
  initial: { status: "reading" },
  open: () => stateAfter,
};

/** The sections with `section` where its provider stood, or at the end for a new provider. */
function withSection(
  sections: readonly ProviderSection[],
  section: ProviderSection,
): readonly ProviderSection[] {
  const at = sections.findIndex((held) => held.provider === section.provider);
  return at < 0 ? [...sections, section] : sections.with(at, section);
}
