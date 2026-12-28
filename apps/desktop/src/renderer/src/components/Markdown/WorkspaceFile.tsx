import { createContext, useContext, useLayoutEffect, useMemo, useRef } from "react";
import { FILE_PATH_MAX_LEN } from "@ai-sidekicks/contracts/free-form-string";
import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import type { ReviewCheckout } from "@ai-sidekicks/contracts/repo/git-reads";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { isFileDestination, printedLinkText } from "#renderer/lib/text/printed-address.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import type { ProjectPicture } from "#renderer/services/daemon/session/project-picture.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { InlineRefusal } from "../Refusal/InlineRefusal.js";
import { paintWhenUnselected } from "./highlight/selection.js";
import { useWorkspaceOpen } from "./hooks/useWorkspaceOpen.js";

/** An already resolved Markdown link stays tied to the checkout that supplied it. */
export type CheckedFile = TranscriptFile & {
  readonly candidate: string;
  readonly checkout: ReviewCheckout;
};

/** A pending check differs from a name that has already been ruled out. */
export type PictureCandidate =
  | { readonly file: CheckedFile }
  | "loading"
  | "unavailable"
  | "refused";

/** A conversation picture opens through its original selection. */
export interface ConversationPicture {
  readonly source: ArtifactId | ProjectPicture;
  readonly open: ((name: string) => void) | undefined;
}

/** The session checks only names visible in the conversation. */
export interface WorkspaceFileLinks {
  readonly isProject: boolean;
  readonly subscribe: (paths: ReadonlySet<string>, listener: () => void) => () => void;
  readonly file: (path: string) => CheckedFile | undefined;
  readonly pictures?: {
    readonly candidate: (path: string) => PictureCandidate;
    readonly read: (
      file: CheckedFile,
      signal: AbortSignal,
    ) => Promise<DaemonReply<ConversationPicture | undefined>>;
  };
  readonly open:
    | ((file: CheckedFile | TranscriptFile, signal: AbortSignal) => Promise<Refusal | undefined>)
    | undefined;
  /** Show a diagram in the conversation's picture reader when this view owns one. */
  readonly openDiagram?: ((source: string, name: string) => void) | undefined;
  /** Review is available only in project conversations. */
  readonly openChanges:
    | ((signal: AbortSignal, request?: ChangeRequestIdentity) => Promise<Refusal | undefined>)
    | undefined;
}

/** Only conversation panes supply a workspace. */
export const WorkspaceFiles: React.Context<WorkspaceFileLinks | undefined> = createContext<
  WorkspaceFileLinks | undefined
>(undefined);

/** Only local names that fit a path request can join the workspace watch. */
export function isWorkspaceCandidate(path: string): boolean {
  return fitsPath(path) && isFileDestination(path);
}

/** Keep the text verbatim until the session confirms the names of files in this passage. */
export function WorkspaceFile(source: FileSource): React.JSX.Element {
  const links = useContext(WorkspaceFiles);
  if (!links?.open)
    return (
      <>
        {"prose" in source
          ? source.renderProse
            ? source.renderProse(source.prose, 0)
            : source.prose
          : source.children}
      </>
    );
  return <CandidateLinks source={source} links={links} open={links.open} />;
}

interface WorkspaceFileProps {
  readonly path: string;
  readonly isNamed?: boolean;
  readonly children: React.ReactNode;
}

type FileSource =
  | WorkspaceFileProps
  | {
      readonly prose: string;
      readonly renderProse?: ((value: string, start: number) => React.ReactNode) | undefined;
    };
type OpenFile = NonNullable<WorkspaceFileLinks["open"]>;

function CandidateLinks({
  source,
  links,
  open,
}: {
  readonly source: FileSource;
  readonly links: WorkspaceFileLinks;
  readonly open: OpenFile;
}): React.JSX.Element {
  const label = useRef<HTMLSpanElement>(null);
  const isProse = "prose" in source;
  const text = isProse ? source.prose : source.path;
  const mentions = useMemo(() => mentionsIn(text, isProse), [text, isProse]);
  const paths = useMemo(() => new Set(mentions.map(({ path }) => path)), [mentions]);
  const key = isProse ? `prose:${text}` : `path:${text}`;
  const { value: files, publish } = useSubjectScopedState(links, key, () =>
    checkedFiles(links, paths),
  );
  useLayoutEffect(() => {
    if (paths.size === 0) return;
    let cancel: (() => void) | undefined;
    const refresh = (): void => {
      cancel?.();
      cancel = paintWhenUnselected(label.current, () =>
        publish((previous) => checkedFiles(links, paths, previous)),
      );
    };
    const detach = links.subscribe(paths, refresh);
    refresh();
    return () => {
      cancel?.();
      detach();
    };
  }, [links, paths, publish]);

  if (isProse) {
    return <span ref={label}>{drawFiles(source, mentions, files, open)}</span>;
  }
  const file = files.get(text);
  return (
    <span ref={label}>
      {file ? <FileLink {...source} file={file} open={open} /> : source.children}
    </span>
  );
}

function checkedFiles(
  links: WorkspaceFileLinks,
  paths: ReadonlySet<string>,
  previous?: ReadonlyMap<string, CheckedFile>,
): ReadonlyMap<string, CheckedFile> {
  const files = new Map<string, CheckedFile>();
  let unchanged = true;
  for (const path of paths) {
    const file = links.file(path);
    if (file) files.set(path, file);
    if (file !== previous?.get(path)) unchanged = false;
  }
  return previous && unchanged ? previous : files;
}

function FileLink(
  props: WorkspaceFileProps & {
    readonly file: CheckedFile;
    readonly open: OpenFile;
  },
): React.JSX.Element {
  const { file, path } = props;
  const { run, refusal } = useWorkspaceOpen(file, path);
  const action = `Open ${path}`;
  // A workspace file has no browser address. Keep the text selectable and give the
  // link its normal keyboard action without exposing a filesystem URL.
  const link = (
    <span
      role="link"
      tabIndex={0}
      className="meridian-web-link"
      data-address={props.isNamed ? path : undefined}
      aria-label={props.isNamed ? undefined : action}
      onKeyDown={(event) => {
        if (event.key !== "Enter") return;
        event.preventDefault();
        event.stopPropagation();
        if (!event.repeat) event.currentTarget.click();
      }}
      onClick={(event) => {
        event.stopPropagation();
        const selection = event.currentTarget.ownerDocument.getSelection();
        if (
          event.detail !== 0 &&
          selection &&
          !selection.isCollapsed &&
          selection.containsNode(event.currentTarget, true)
        ) {
          return;
        }
        run((signal) => props.open(file, signal));
      }}
    >
      {props.children}
    </span>
  );
  return (
    <>
      {props.isNamed ? (
        <HoverLabel text={action} textRole="description">
          {link}
        </HoverLabel>
      ) : (
        link
      )}
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  );
}

interface Mention {
  readonly start: number;
  readonly path: string;
}

// Keep sentence punctuation outside the link. Inline code and Markdown destinations can
// name arbitrary files, including names with spaces.
const CANDIDATE = /[^\s<>]+/gu;
const WRAPPERS = new Map([
  ["(", ")"],
  ["[", "]"],
  ["{", "}"],
  ["'", "'"],
  ['"', '"'],
  ["`", "`"],
  ["“", "”"],
  ["‘", "’"],
]);

function fitsPath(path: string): boolean {
  if (!path || path.includes("\0")) return false;
  return (
    path.length <= FILE_PATH_MAX_LEN ||
    (path.length <= FILE_PATH_MAX_LEN * 2 && [...path].length <= FILE_PATH_MAX_LEN)
  );
}

function mentionsIn(text: string, isProse: boolean): readonly Mention[] {
  if (!isProse) return isWorkspaceCandidate(text) ? [{ start: 0, path: text }] : [];
  const mentions: Mention[] = [];
  for (const match of text.matchAll(CANDIDATE)) {
    const candidate = printedLinkText(match[0]);
    let left = 0;
    let right = candidate.length;
    while (
      left + 1 < right &&
      WRAPPERS.get(candidate.charAt(left)) === candidate.charAt(right - 1)
    ) {
      left += 1;
      right -= 1;
    }
    const path = left === 0 ? candidate : printedLinkText(candidate.slice(left, right));
    if (!isWorkspaceCandidate(path)) continue;
    mentions.push({ start: match.index + left, path });
  }
  return mentions;
}

function drawFiles(
  { prose: text, renderProse }: Extract<FileSource, { prose: string }>,
  mentions: readonly Mention[],
  files: ReadonlyMap<string, CheckedFile>,
  open: OpenFile,
): React.ReactNode {
  const prose = (start: number, end?: number): React.ReactNode => {
    const part = text.slice(start, end);
    return renderProse ? renderProse(part, start) : part;
  };
  if (files.size === 0) return prose(0);
  const parts: React.ReactNode[] = [];
  let offset = 0;
  for (const { start, path } of mentions) {
    const file = files.get(path);
    if (!file) continue;
    parts.push(prose(offset, start));
    parts.push(
      <FileLink key={start} path={path} file={file} open={open}>
        {path}
      </FileLink>,
    );
    offset = start + path.length;
  }
  return [...parts, prose(offset)];
}
