import type { EffortToggleSelection } from "@ai-sidekicks/contracts/agent/provider-binding";
import type { LastLeadModel } from "@ai-sidekicks/contracts/machine/settings";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";

import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";

/** Lead choices stay with an unsent draft when the window shows another view. */
export class DraftLeadSelection {
  readonly #changes = new Emitter<void>("draft lead selection");
  #selection: Selection = {};

  public readonly snapshot = (): Selection => this.#selection;
  public readonly subscribe = (listener: () => void): (() => void) =>
    this.#changes.subscribe(listener);

  /** The driver applies the chosen effort. Speed belongs to the previous model's levels. */
  public chooseModel(
    model: NonNullable<Selection["model"]>,
    outputSpeed: string | undefined,
    effortToggle?: EffortToggleSelection,
  ): void {
    const { outputSpeed: _previous, ...selection } = this.#selection;
    this.#selection = {
      ...selection,
      ...(outputSpeed === undefined ? {} : { outputSpeed }),
      model,
      effortToggle,
    };
    this.#changes.emit();
  }

  /** An effort or speed pick keeps its provider without selecting a preview model. */
  public choose(change: Selection): void {
    this.#selection = { ...this.#selection, ...change };
    this.#changes.emit();
  }
}

/** Only changes made on this draft. The service owns what a new draft starts on. */
interface Selection {
  readonly effortToggle?: EffortToggleSelection | undefined;
  readonly model?:
    | LastLeadModel
    | (Pick<LastLeadModel, "providerName" | "effort"> & { readonly modelId?: never });
  readonly outputSpeed?: string;
  readonly permissionLevel?: PermissionLevel;
  readonly sessionMode?: SessionMode;
}

/** One selection for each draft, shared by all views over it. */
export const DRAFT_LEAD: HeldValueKey<DraftLeadSelection> = new HeldValueKey<DraftLeadSelection>();
