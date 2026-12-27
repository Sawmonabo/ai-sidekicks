import { useCallback, useContext, useSyncExternalStore } from "react";

import {
  WorkspaceFiles,
  isWorkspaceCandidate,
  type ConversationPicture,
  type PictureCandidate,
} from "#renderer/components/Markdown/WorkspaceFile.js";
import { MessagePicture } from "#renderer/components/MessagePicture/MessagePicture.js";
import { useMessagePicture } from "#renderer/services/artifacts/hooks/useMessagePicture.js";
import { ChatArtifacts } from "#renderer/services/artifacts/hooks/useSessionArtifacts.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { StoredPicture } from "../../queue/components/MessageFiles.js";

/** A named local file or a saved picture in this conversation. Never load an authored URL. */
export function ProsePicture(props: {
  readonly address: string;
  readonly alt: string;
}): React.JSX.Element {
  const list = useContext(ChatArtifacts);
  const links = useContext(WorkspaceFiles);
  const { address, alt } = props;
  const pictures = links?.pictures;
  const local = isWorkspaceCandidate(address);
  const name = alt || (local ? address : "Picture");
  const entry =
    list?.state.kind === "listed"
      ? list.state.rows.find((row) => row.kind === "file" && row.manifest.id === address)
      : undefined;
  const resolve = local && !entry && pictures !== undefined;
  const subscribe = useCallback(
    (listener: () => void) =>
      resolve && links ? links.subscribe(new Set([address]), listener) : () => undefined,
    [address, links, resolve],
  );
  const snapshot = useCallback(
    (): PictureCandidate => (resolve && pictures ? pictures.candidate(address) : "unavailable"),
    [address, pictures, resolve],
  );
  const current = useSyncExternalStore(subscribe, snapshot, snapshot);
  const file = typeof current === "string" ? undefined : current.file;
  // The mount notice may arrive before the saved version. Ask again only when
  // this path gains a different set of listed versions, never on an unrelated list refresh.
  const versions =
    file && list?.state.kind === "listed"
      ? list.state.rows
          .flatMap((row) =>
            row.kind === "file" && row.path === file.path
              ? [`${row.manifest.id}/${String(row.versionCount)}`]
              : [],
          )
          .join(",")
      : "";
  const read = useCallback(
    (_: string | undefined, signal: AbortSignal) => file && pictures?.read(file, signal),
    [file, pictures],
  );
  type Reading = DaemonReply<ConversationPicture | undefined>;
  const { value: reply } = useSubjectRead<Reading, Reading | undefined>(
    read,
    versions,
    read,
    { unsettled: () => undefined, settled: (value) => value },
    typeof current === "string" ? 0 : current,
  );
  if (list && entry?.kind === "file") {
    const mediaType = entry.manifest.metadata["mediaType"];
    if (typeof mediaType === "string" && mediaType.startsWith("image/")) {
      return (
        <StoredPicture
          artifactId={entry.manifest.id}
          name={alt || entry.path}
          open={() => list.open(entry)}
        />
      );
    }
  }
  if (reply?.status === "served" && reply.value)
    return <CheckedPicture name={name} picture={reply.value} />;
  const status =
    typeof current === "string"
      ? current
      : reply === undefined
        ? "loading"
        : reply.status === "refused"
          ? "refused"
          : "unavailable";
  return (
    <MessagePicture
      name={name}
      open={undefined}
      picture={{ canvas: null, size: undefined, status }}
    />
  );
}

function CheckedPicture({
  name,
  picture,
}: {
  readonly name: string;
  readonly picture: ConversationPicture;
}): React.JSX.Element {
  const reading = useMessagePicture(picture.source);
  const { open } = picture;
  return (
    <MessagePicture name={name} open={open ? () => open(name) : undefined} picture={reading} />
  );
}
