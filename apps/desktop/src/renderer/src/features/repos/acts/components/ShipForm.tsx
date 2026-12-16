import { useState } from "react";
import type {
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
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
  readonly disabled: boolean;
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
  disabled,
  submit,
  cancel,
}: ShipFormProps): React.JSX.Element {
  const isCommit = act === "commit";
  const [subject, setSubject] = useState(isCommit ? "" : context.proposedTitle);
  const [body, setBody] = useState(isCommit ? "" : context.proposedDescription);
  const [options, setOptions] = useState({
    base: context.baseBranch,
    draft: false,
    reviewers: [] as string[],
    labels: [] as string[],
  });
  const { generateCommit, generateChangeRequest, isGenerating, failure, unreadPaths } =
    useGenerateText(bridge, sessionId);
  function generate(): void {
    if (isCommit)
      generateCommit((text) => {
        setSubject(text.subject);
        setBody(text.body);
      });
    else
      generateChangeRequest((text) => {
        setSubject(text.title);
        setBody(text.description);
      });
  }
  const length = Array.from(subject).length;
  const count = context.uncommittedFileCount;
  const request: GitActionPreviewRequest | undefined =
    subject.trim() === "" || isGenerating
      ? undefined
      : isCommit
        ? { act, sessionId, formValues: { subject, body } }
        : { act, sessionId, formValues: { title: subject, description: body, ...options } };
  return (
    <div hidden={disabled}>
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
            onChange={(event) => setSubject(event.currentTarget.value)}
          />
        </label>
        <label className="meridian-form__field">
          {isCommit ? "Body" : "Description"}
          <textarea
            className="meridian-form__input"
            value={body}
            disabled={isGenerating}
            onChange={(event) => setBody(event.currentTarget.value)}
          />
        </label>
        {failure !== undefined && <div data-state="failed">{failure}</div>}
        {unreadPaths.length > 0 && (
          <div>
            Couldn't read {new Intl.ListFormat("en").format(unreadPaths)}, so the text doesn't cover
            them.
          </div>
        )}
        {!isCommit && (
          <RequestOptions
            bridge={bridge}
            sessionId={sessionId}
            repoMountId={repoMountId}
            options={options}
            change={setOptions}
          />
        )}
        <div className="meridian-ship__buttons">
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={isGenerating}
            onClick={generate}
          >
            {isGenerating ? "Generating…" : "Generate"}
          </button>
          <button type="button" className="meridian-clickable-word" onClick={cancel}>
            Cancel
          </button>
          {!disabled && submit(request)}
        </div>
      </div>
    </div>
  );
}
