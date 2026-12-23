import { useState } from "react";
import type {
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
  GitCommitMessageGenerateResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useGenerateText } from "../hooks/useGenerateText.js";
import { RequestOptions } from "./RequestOptions.js";

interface ShipFormProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly repoMountId: RepoMountId;
  readonly context: GitBranchContextReadResponse;
  readonly act: "commit" | "openChangeRequest";
  readonly hidden: boolean;
  readonly isCurrent: boolean;
  readonly waitReason: string | undefined;
  readonly submit: (request: GitActionPreviewRequest | undefined) => React.JSX.Element;
  readonly cancel: () => void;
}

const SUBJECT_GUIDE = 72;

/** Keep edits local to the open form, including suggestions the reader rewrites. */
export function ShipForm({
  bridge,
  sessionId,
  repoMountId,
  act,
  context,
  hidden,
  isCurrent,
  waitReason,
  submit,
  cancel,
}: ShipFormProps): React.JSX.Element {
  const isCommit = act === "commit";
  const [draft, setDraft] = useState<GitCommitMessageGenerateResponse>(() => ({
    subject: isCommit ? "" : context.proposedTitle,
    body: isCommit ? "" : context.proposedDescription,
    unreadPaths: [],
  }));
  const { subject, body, unreadPaths } = draft;
  const [options, setOptions] = useState({
    base: context.baseBranch,
    draft: false,
    reviewers: [] as string[],
    labels: [] as string[],
  });
  const { generate, isGenerating, failure } = useGenerateText(
    bridge,
    sessionId,
    isCommit ? undefined : options.base,
  );
  const length = Array.from(subject).length;
  const count = context.uncommittedFileCount;
  const request: GitActionPreviewRequest | undefined =
    subject.trim() === "" || isGenerating
      ? undefined
      : isCommit
        ? { act, sessionId, formValues: { subject, body } }
        : { act, sessionId, formValues: { title: subject, description: body, ...options } };
  return (
    <div hidden={hidden}>
      <div className="meridian-ship__form">
        {isCommit && (
          <span>
            Commits all {formatCount(count)} changed {count === 1 ? "file" : "files"}
          </span>
        )}
        <label className="meridian-form__field">
          <span className="meridian-ship__line">
            {isCommit ? "Subject" : "Title"}
            {isCommit && (
              <span data-over-guide={length > SUBJECT_GUIDE}>
                {formatCount(length)} / {SUBJECT_GUIDE}
              </span>
            )}
          </span>
          <input
            className="meridian-form__input"
            value={subject}
            disabled={isGenerating}
            onChange={(event) => setDraft({ ...draft, subject: event.currentTarget.value })}
          />
        </label>
        <label className="meridian-form__field">
          {isCommit ? "Body" : "Description"}
          <textarea
            className="meridian-form__input"
            value={body}
            disabled={isGenerating}
            onChange={(event) => setDraft({ ...draft, body: event.currentTarget.value })}
          />
        </label>
        {failure !== undefined && <div data-state="failed">{failure}</div>}
        {unreadPaths.length > 0 && (
          <div>
            Couldn't read {new Intl.ListFormat("en").format(unreadPaths)}, so the text doesn't cover{" "}
            {unreadPaths.length === 1 ? "it" : "them"}.
          </div>
        )}
        {!isCommit && (
          <fieldset className="meridian-ship__options" disabled={isGenerating}>
            <RequestOptions
              bridge={bridge}
              sessionId={sessionId}
              repoMountId={repoMountId}
              options={options}
              change={setOptions}
            />
          </fieldset>
        )}
        <div className="meridian-ship__buttons">
          <HoverLabel text={waitReason} textRole="description">
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={!isCurrent || isGenerating}
              aria-disabled={waitReason !== undefined}
              onClick={() => {
                if (waitReason === undefined) generate(setDraft);
              }}
            >
              {isGenerating ? "Generating…" : "Generate"}
            </button>
          </HoverLabel>
          <button type="button" className="meridian-clickable-word" onClick={cancel}>
            Cancel
          </button>
          {!hidden && submit(request)}
        </div>
      </div>
    </div>
  );
}
