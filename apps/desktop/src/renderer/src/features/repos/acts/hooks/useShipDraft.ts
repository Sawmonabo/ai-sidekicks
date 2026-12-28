import { useState, useSyncExternalStore } from "react";
import type {
  ChangeRequestFormValues,
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
  GitCommitMessageGenerateResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import { requestWords } from "#renderer/lib/change-request.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { temporaryInput } from "#renderer/store/drafts.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Only the two Git actions with editable fields have a local draft. */
export type ShipFormAction = Extract<GitActionPreviewRequest, { formValues: unknown }>["act"];

/** The inputs still being typed are not reviewer or label selections until accepted. */
export interface RequestFields {
  readonly options: Omit<ChangeRequestFormValues, "title" | "description">;
  readonly reviewerInput: string;
  readonly labelInput: string;
}

interface Fields extends RequestFields {
  readonly message: GitCommitMessageGenerateResponse;
}

interface ShipDraft {
  readonly fields: Fields;
  readonly initial: Fields;
  readonly label: string;
  readonly act: ShipFormAction;
}

const DRAFTS = new HeldValueKey<ShipDrafts>();

/** Closing a pane keeps changed fields only. Never carry a command, preview or press with them. */
export function useShipDraft(
  session: SessionStore,
  repoMountId: RepoMountId,
  worktree: string | undefined,
  context: GitBranchContextReadResponse,
  act: ShipFormAction,
  host: GitBranchContextReadResponse["hostKind"],
): {
  readonly fields: Fields;
  readonly write: (patch: Partial<Fields>) => void;
  readonly discard: () => void;
} {
  const drafts = session.heldValues.valueOf(DRAFTS, () => {
    const owner = new ShipDrafts();
    temporaryInput(session.heldValues).recovery.register(owner.unsent, owner.subscribe);
    return owner;
  });
  const key = JSON.stringify([repoMountId, worktree, context.headBranch, act, host]);
  const held = useSyncExternalStore(drafts.subscribe, () => drafts.read(key));
  const [seed] = useState<Fields>(
    () =>
      held?.initial ?? {
        message: {
          subject: act === "commit" ? "" : context.proposedTitle,
          body: act === "commit" ? "" : context.proposedDescription,
          unreadPaths: [],
        },
        options: { base: context.baseBranch, draft: false, reviewers: [], labels: [] },
        reviewerInput: "",
        labelInput: "",
      },
  );
  const initial = held?.initial ?? seed;
  const fields = held?.fields ?? initial;
  const name = act === "commit" ? "Commit" : requestWords(host).name;
  const label = [name, worktree, context.headBranch].filter(Boolean).join(" · ");
  return {
    fields,
    write: (patch: Partial<Fields>) => {
      const next = { ...fields, ...patch };
      const { message, options, reviewerInput, labelInput } = next;
      const unchanged =
        message.subject === initial.message.subject &&
        message.body === initial.message.body &&
        !message.unreadPaths.length &&
        options.base === initial.options.base &&
        !options.draft &&
        !options.reviewers.length &&
        !options.labels.length &&
        !reviewerInput &&
        !labelInput;
      drafts.replace(key, held, unchanged ? undefined : { fields: next, initial, label, act });
    },
    discard: () => drafts.replace(key, held, undefined),
  };
}

class ShipDrafts {
  readonly #drafts = new Map<string, ShipDraft>();
  readonly #changes = new Emitter<void>("ship drafts");
  public readonly subscribe = (notify: () => void) => this.#changes.subscribe(notify);
  public readonly unsent = () =>
    Array.from(this.#drafts, ([key, draft]) => ({
      label: draft.label,
      get text() {
        return draftText(draft);
      },
      discard: () => this.replace(key, draft, undefined),
    }));

  public read(key: string): ShipDraft | undefined {
    return this.#drafts.get(key);
  }

  public replace(key: string, expected: ShipDraft | undefined, next: ShipDraft | undefined): void {
    if (this.read(key) !== expected || expected === next) return;
    if (next) this.#drafts.set(key, next);
    else this.#drafts.delete(key);
    this.#changes.emit();
  }
}

function draftText({ fields, act }: ShipDraft): string {
  const {
    message: { subject, body },
    options,
    reviewerInput,
    labelInput,
  } = fields;
  const text = body ? subject + "\n\n" + body : subject;
  if (act === "commit") return text;
  const { reviewers, labels } = options;
  return [
    text,
    "",
    "Base · " + options.base,
    ...(options.draft ? ["Open as draft"] : []),
    ...(reviewers.length ? ["Reviewers · " + reviewers.join(", ")] : []),
    ...(reviewerInput ? ["Reviewer input · " + reviewerInput] : []),
    ...(labels.length ? ["Labels · " + labels.join(", ")] : []),
    ...(labelInput ? ["Label input · " + labelInput] : []),
  ].join("\n");
}
