import { useContext } from "react";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { MessagePicture } from "#renderer/components/MessagePicture/MessagePicture.js";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import { ChildNavigationContext } from "#renderer/registries/transcript/child.js";
import { useMessagePicture } from "#renderer/services/artifacts/hooks/useMessagePicture.js";
import { hasDocumentReader } from "#renderer/services/artifacts/hooks/useOpenArtifact.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SentFile } from "#renderer/store/session/sent-messages.js";
import { ConversationArtifacts } from "../../rows/ConversationFiles.js";

/** The same files stay under a user turn as its local press becomes a queued and then a sent row. */
export function MessageFiles(props: {
  readonly sessionId?: string | undefined;
  readonly files?: readonly SentFile[] | undefined;
  readonly attachments?: readonly MessageAttachmentSummary[] | undefined;
}): React.JSX.Element {
  const clock = useClock();
  const openArtifact = useContext(ConversationArtifacts);
  const canOpenPanes = useContext(ChildNavigationContext);
  const { sessionId } = props;
  return (
    <>
      {props.attachments?.map((file) =>
        sessionId === undefined ||
        openArtifact === undefined ||
        file.fileName === undefined ||
        (!canOpenPanes && !hasDocumentReader(file)) ? (
          <AttachmentChip
            key={file.artifactId}
            name={attachmentName(file)}
            sizeBytes={file.sizeBytes}
          />
        ) : (
          <StoredFile
            key={file.artifactId}
            open={() =>
              openArtifact({
                sessionId,
                artifactId: file.artifactId,
                name: file.fileName,
                mimeType: file.mimeType,
              })
            }
            file={file}
          />
        ),
      ) ??
        props.files?.map((file) => (
          <AttachmentChip
            key={file.id}
            name={file.name}
            sizeBytes={file.sizeBytes}
            copying={file.isCopying === true ? clock : undefined}
          />
        ))}
    </>
  );
}

/** A picture from either a sent turn or a link in the conversation. */
export function StoredPicture({
  artifactId,
  name,
  open,
}: {
  readonly artifactId: ArtifactId;
  readonly name: string;
  readonly open: () => void;
}): React.JSX.Element {
  const picture = useMessagePicture(artifactId);
  return <MessagePicture name={name} open={open} picture={picture} />;
}

function StoredFile({
  open,
  file,
}: {
  readonly open: () => void;
  readonly file: Extract<MessageAttachmentSummary, { fileName: string }>;
}): React.JSX.Element {
  const { artifactId, fileName: name, mimeType, sizeBytes, markCount } = file;
  return mimeType.startsWith("image/") ? (
    <StoredPicture artifactId={artifactId} name={name} open={open} />
  ) : (
    <AttachmentChip name={name} sizeBytes={sizeBytes} markCount={markCount} open={open} />
  );
}
