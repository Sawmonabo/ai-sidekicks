import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SentFile } from "#renderer/store/session/sent-messages.js";
import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";

/** A waiting message keeps its chips while the queue takes over from the press. */
export function MessageFiles(props: {
  readonly files: readonly SentFile[] | undefined;
  readonly attachments?: readonly MessageAttachmentSummary[] | undefined;
}): React.JSX.Element {
  const clock = useClock();
  return (
    <>
      {props.attachments?.map((file) => (
        <AttachmentChip
          key={file.artifactId}
          name={attachmentName(file)}
          sizeBytes={file.sizeBytes}
        />
      )) ??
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
