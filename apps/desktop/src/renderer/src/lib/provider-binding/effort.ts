import { AUTO_EFFORT } from "@ai-sidekicks/contracts/agent/definition";
import type { EffortScope } from "@ai-sidekicks/contracts/agent/provider-binding";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { SessionMode } from "@ai-sidekicks/contracts/session/controls/methods";

/** Keep the previous level with its native conversation, including across a draft's first send. */
export class EffortHistory {
  readonly #levels = new Map<string, Partial<Record<SessionMode, string>>>();

  /** Follow the same selection through the first provider opening and every manual pick. */
  public observe(
    scope: EffortScope,
    mode: SessionMode,
    level: string | null,
    toggled: string,
  ): void {
    const previous = this.#for(scope);
    // Auto clears the native level. It cannot replace the last concrete choice.
    if (level !== null && level !== AUTO_EFFORT && level !== toggled) previous[mode] = level;
  }

  /** A model move can invalidate the old level. Only the driver supplies an alternative. */
  public restore(scope: EffortScope, mode: SessionMode, model: ProviderModel): string | undefined {
    const level = this.#for(scope)[mode];
    return level !== undefined && model.effortLevels?.includes(level)
      ? level
      : model.effortToggle?.fallback;
  }

  #for(scope: EffortScope): Partial<Record<SessionMode, string>> {
    // Only a draft needs the account to identify it. A conversation can change payers.
    const draft = `draft:${scope.account}`;
    const key = scope.conversation === undefined ? draft : `conversation:${scope.conversation}`;
    const held = this.#levels.get(key);
    if (held !== undefined) return held;
    const levels = this.#levels.get(draft) ?? {};
    this.#levels.delete(draft);
    this.#levels.set(key, levels);
    return levels;
  }
}

/** Read a level in shared words and leave a new level as the provider gave it. */
export function effortWord(level: string): string {
  return level === "xhigh" ? "extra high" : level;
}
