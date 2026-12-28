import type {
  GitActionPreviewRequest,
  GitBranchContextReadResponse,
} from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useGenerateText } from "../hooks/useGenerateText.js";
import { useShipDraft, type ShipFormAction } from "../hooks/useShipDraft.js";
import { RequestOptions } from "./RequestOptions.js";

interface ShipFormProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly session: SessionStore;
  readonly worktreeName: string | undefined;
  readonly host: GitBranchContextReadResponse["hostKind"];
  readonly repoMountId: RepoMountId;
  readonly context: GitBranchContextReadResponse;
  readonly act: ShipFormAction;
  readonly hidden: boolean;
  readonly isCurrent: boolean;
  readonly waitReason: string | undefined;
  readonly submit: (
    request: GitActionPreviewRequest | undefined,
    confirmed: () => void,
  ) => React.JSX.Element;
  readonly cancel: () => void;
}

const SUBJECT_GUIDE = 72;

/** Restore edits only to their original checkout and action. */
export function ShipForm({
  bridge,
  sessionId,
  session,
  worktreeName,
  host,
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
  const { fields, write, discard } = useShipDraft(
    session,
    repoMountId,
    worktreeName,
    context,
    act,
    host,
  );
  const { message, options } = fields;
  const { subject, body, unreadPaths } = message;
  const { generate, isGenerating, failure } = useGenerateText(
    bridge,
    sessionId,
    isCommit ? undefined : options.base,
  );
  const length = Array.from(subject).length;
  const count = context.uncommittedFileCount;
  const request: GitActionPreviewRequest | undefined =
    subject.trim() === "" || isGenerating || fields.reviewerInput || fields.labelInput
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
            onChange={(event) =>
              write({ message: { ...message, subject: event.currentTarget.value } })
            }
          />
        </label>
        <label className="meridian-form__field">
          {isCommit ? "Body" : "Description"}
          <textarea
            className="meridian-form__input"
            value={body}
            disabled={isGenerating}
            onChange={(event) =>
              write({ message: { ...message, body: event.currentTarget.value } })
            }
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
              fields={fields}
              change={write}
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
                if (waitReason === undefined) generate((message) => write({ message }));
              }}
            >
              {isGenerating ? "Generating…" : "Generate"}
            </button>
          </HoverLabel>
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => {
              discard();
              cancel();
            }}
          >
            Cancel
          </button>
          {!hidden && submit(request, discard)}
        </div>
      </div>
    </div>
  );
}
