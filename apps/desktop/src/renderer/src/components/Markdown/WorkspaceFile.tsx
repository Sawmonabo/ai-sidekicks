import { createContext, useCallback, useContext, useSyncExternalStore } from "react";
import { FILE_PATH_MAX_LEN } from "@ai-sidekicks/contracts/free-form-string";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";
import { useWorkspaceOpen } from "./hooks/useWorkspaceOpen.js";

/** An already resolved Markdown link stays tied to the checkout that supplied it. */
export type CheckedFile = TranscriptFile & { readonly checkout: ReviewCheckout };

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
export function WorkspaceFile(props: {
  readonly path: string;
  readonly isNamed?: boolean;
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const links = useContext(WorkspaceFiles);
  const path = props.path;
  const subscribe = useCallback(
    (listener: () => void) => {
      if (!links?.open || !path || path.includes("\0") || [...path].length > FILE_PATH_MAX_LEN) {
        return () => undefined;
      }
      return links.subscribe(path, listener);
    },
    [links, path],
  );
  const read = (): CheckedFile | undefined => links?.file(path);
  const file = useSyncExternalStore(subscribe, read, read);
  if (!links?.open || !file) return <>{props.children}</>;
  return <FileLink {...props} file={file} open={links.open} />;
}

function FileLink(props: {
  readonly path: string;
  readonly isNamed?: boolean;
  readonly children: React.ReactNode;
  readonly file: CheckedFile;
  readonly open: NonNullable<WorkspaceFileLinks["open"]>;
}): React.JSX.Element {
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
