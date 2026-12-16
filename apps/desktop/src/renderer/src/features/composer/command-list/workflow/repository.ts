import type { ProjectId } from "@ai-sidekicks/contracts/project";
import { Emitter } from "#renderer/lib/emitter.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";

interface ProjectQuestion {
  readonly answer: (project: ProjectId | undefined) => void;
}

class RepositoryChoice {
  readonly #changes = new Emitter<void>("workflow repository");
  #question: ProjectQuestion | undefined;

  public subscribe = (listener: () => void): (() => void) => this.#changes.subscribe(listener);

  public question = (): ProjectQuestion | undefined => this.#question;

  public choose(): Promise<ProjectId | undefined> {
    if (this.#question !== undefined) return Promise.resolve(undefined);
    return new Promise((resolve) => {
      this.#question = {
        answer: (project) => {
          this.#question = undefined;
          this.#changes.emit();
          resolve(project);
        },
      };
      this.#changes.emit();
    });
  }
}

const CHOICE = new HeldValueKey<RepositoryChoice>();

/** Keeps a run's repository question across the handoff from first send to the open session. */
export function repositoryChoiceFor(session: SessionStore): RepositoryChoice {
  return session.heldValues.valueOf(CHOICE, () => new RepositoryChoice());
}
