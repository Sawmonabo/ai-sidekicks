import { createContext, useContext, useLayoutEffect, useRef } from "react";
import { FILE_PATH_MAX_LEN } from "@ai-sidekicks/contracts/free-form-string";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";
import { paintWhenUnselected } from "./highlight/selection.js";
import { useWorkspaceOpen } from "./hooks/useWorkspaceOpen.js";

/** An already resolved Markdown link stays tied to the checkout that supplied it. */
export type CheckedFile = TranscriptFile & {
  readonly candidate: string;
  readonly checkout: ReviewCheckout;
};

/** The session checks only names visible in the conversation. */
export interface WorkspaceFileLinks {
  readonly isProject: boolean;
  readonly subscribe: (path: string, listener: () => void) => () => void;
  readonly file: (path: string) => CheckedFile | undefined;
  readonly open:
    | ((file: CheckedFile | TranscriptFile, signal: AbortSignal) => Promise<Refusal | undefined>)
    | undefined;
  /** Review is available only in project conversations. */
  readonly openChanges: ((signal: AbortSignal) => Promise<Refusal | undefined>) | undefined;
}

/** Only conversation panes supply a workspace. */
export const WorkspaceFiles: React.Context<WorkspaceFileLinks | undefined> = createContext<
  WorkspaceFileLinks | undefined
>(undefined);

/** Keep the label verbatim while the workspace answers or if the candidate is not a file. */
export function WorkspaceFile(props: WorkspaceFileProps): React.JSX.Element {
  const links = useContext(WorkspaceFiles);
  const path = props.path;
  if (!links?.open || !path || path.includes("\0") || [...path].length > FILE_PATH_MAX_LEN) {
    return <>{props.children}</>;
  }
  return <CandidateLink {...props} links={links} open={links.open} />;
}

interface WorkspaceFileProps {
  readonly path: string;
  readonly isNamed?: boolean;
  readonly children: React.ReactNode;
}

function CandidateLink({
  links,
  open,
  ...props
}: WorkspaceFileProps & {
  readonly links: WorkspaceFileLinks;
  readonly open: NonNullable<WorkspaceFileLinks["open"]>;
}): React.JSX.Element {
  const label = useRef<HTMLSpanElement>(null);
  const path = props.path;
  const { value: file, publish } = useSubjectScopedState(links, path, () => links.file(path));
  useLayoutEffect(() => {
    let cancel: (() => void) | undefined;
    const refresh = (): void => {
      cancel?.();
      cancel = paintWhenUnselected(label.current, () => publish(links.file(path)));
    };
    const detach = links.subscribe(path, refresh);
    refresh();
    return () => {
      cancel?.();
      detach();
    };
  }, [links, path, publish]);
  return (
    <span ref={label}>
      {file ? <FileLink {...props} file={file} open={open} /> : props.children}
    </span>
  );
}

function FileLink(
  props: WorkspaceFileProps & {
    readonly file: CheckedFile;
    readonly open: NonNullable<WorkspaceFileLinks["open"]>;
  },
): React.JSX.Element {
  const { file, path } = props;
  const { run, refusal } = useWorkspaceOpen(file, path);
  const action = `Open ${path}`;
  const button = (
    <button
      type="button"
      className="meridian-web-link"
      aria-label={props.isNamed ? undefined : action}
      onClick={(event) => {
        event.stopPropagation();
        run((signal) => props.open(file, signal));
      }}
    >
      {props.children}
    </button>
  );
  return (
    <>
      {props.isNamed ? (
        <HoverLabel text={action} textRole="name">
          {button}
        </HoverLabel>
      ) : (
        button
      )}
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  );
}

// Keep sentence punctuation outside the link. Inline code and Markdown destinations can name
// arbitrary files, including names with spaces. Plain prose needs at least one path cue.
const CANDIDATE = /(?<![^\s([{"'`])[^\s<>"'`()[\]{}]+/gu;

/** Distinguish possible paths from ordinary prose before asking the session. */
export function renderWorkspaceFiles(text: string): React.ReactNode {
  const parts: React.ReactNode[] = [];
  let offset = 0;
  for (const match of text.matchAll(CANDIDATE)) {
    const path = match[0].replace(/[.,;:!?]+$/u, "");
    if (
      !path ||
      path.includes("://") ||
      (!/[./\\]/u.test(path) && !/^@.|:\d+$|^[A-Z][\w-]*[A-Z]|file$/u.test(path))
    )
      continue;
    parts.push(text.slice(offset, match.index));
    parts.push(
      <WorkspaceFile key={match.index} path={path}>
        {path}
      </WorkspaceFile>,
    );
    offset = match.index + path.length;
  }
  return offset === 0 ? text : [...parts, text.slice(offset)];
}
