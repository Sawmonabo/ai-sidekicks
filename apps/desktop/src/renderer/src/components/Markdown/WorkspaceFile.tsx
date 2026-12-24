import { createContext, useCallback, useContext, useSyncExternalStore } from "react";
import { FILE_PATH_MAX_LEN } from "@ai-sidekicks/contracts/free-form-string";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";

/** The session checks only names visible in the conversation. */
export interface WorkspaceFileLinks {
  readonly subscribe: (path: string, listener: () => void) => () => void;
  readonly file: (path: string) => TranscriptFile | undefined;
  readonly open: (file: TranscriptFile, literal?: boolean) => Promise<void>;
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
      if (!links || !path || path.includes("\0") || [...path].length > FILE_PATH_MAX_LEN) {
        return () => undefined;
      }
      return links.subscribe(path, listener);
    },
    [links, path],
  );
  const read = (): TranscriptFile | undefined => links?.file(path);
  const file = useSyncExternalStore(subscribe, read, read);
  if (!links || !file) return <>{props.children}</>;
  const action = `Open ${path}`;
  const button = (
    <button
      type="button"
      className="meridian-web-link"
      aria-label={props.isNamed ? undefined : action}
      onClick={(event) => {
        event.stopPropagation();
        void links.open(file);
      }}
    >
      {props.children}
    </button>
  );
  return props.isNamed ? (
    <HoverLabel text={action} textRole="name">
      {button}
    </HoverLabel>
  ) : (
    button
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
