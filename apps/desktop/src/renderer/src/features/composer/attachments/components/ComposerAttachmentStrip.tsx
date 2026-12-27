// The composer's attachment strip: one chip per staged file, its name and size as the daemon found
// them and its own `×`, a chip for each file still copying whose size slot reads `Copying…` past
// the short delay, a pick of several files that was not taken whole saying how many were, and one
// line per file that was not staged. Present only while something is staged, copying or refused,
// so the composer carries no standing tray.

import { useCallback, useState } from "react";
import { createPortal } from "react-dom";
import { refusalCause } from "#renderer/lib/code-words.js";
import { useOpenArtifact } from "#renderer/services/artifacts/hooks/useOpenArtifact.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { draftFiles, hasMissingFiles, type HeldDraftReading } from "../../held-draft/files.js";
import { PickedFileReader } from "./PickedFileReader.js";
import type { DraftFile } from "#renderer/services/daemon/session-draft.js";

import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useReviewNotes } from "#renderer/services/daemon/session/hooks/useReviewNotes.js";
import { ReviewNoteChip } from "./ReviewNoteChip.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { AttachmentChip } from "#renderer/components/AttachmentChip/AttachmentChip.js";
import { attachmentName } from "#renderer/lib/attachment-name.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useLeadProviderName } from "#renderer/services/daemon/session/hooks/useLeadProviderName.js";
import {
  stagingRefusalWords,
  type ComposerStaging,
  type PendingCopy,
  type ComposerStagingSnapshot,
  type StagingRefusalLine,
} from "../staging.js";

import "./ComposerAttachmentStrip.css";

/** What the strip draws: the held draft's staged files and the staging beside them. */
export interface ComposerAttachmentStripProps extends Pick<ComposerProps, "bridge" | "frameStore"> {
  readonly region: React.RefObject<HTMLElement | null>;
  readonly sessionStore?: SessionStore | undefined;
  readonly review?: ComposerProps | undefined;
  readonly reading: HeldDraftReading;
  readonly staging: ComposerStaging;
  readonly snapshot: ComposerStagingSnapshot;
  /** Whether a file drag is over the composer, which tints the strip. */
  readonly isDraggingFiles: boolean;
}

/** The strip, or `null` while nothing is staged, copying, refused or dragged over. */
export function ComposerAttachmentStrip(
  props: ComposerAttachmentStripProps,
): React.JSX.Element | null {
  const clock = useClock();
  const { reading, snapshot, staging, review } = props;
  const files = draftFiles(reading);
  const retryFiles =
    reading.retryFiles && hasMissingFiles(reading) ? reading.retryFiles : undefined;
  const openArtifact = useOpenArtifact(props.frameStore, props.sessionStore);
  const [picked, setPicked] = useState<{ file: PendingCopy; column: Element }>();
  const close = useCallback(() => setPicked(undefined), []);
  const { region } = props;
  const restoreFocus = useCallback(() => {
    if (region.current) draftLineIn(region.current)?.focus({ preventScroll: true });
  }, [region]);
  const session = props.sessionStore;
  function openFile(file: DraftFile): void {
    if (session === undefined || file.fileName === undefined) return;
    const { artifactId, fileName, mimeType } = file;
    const editing = session.composerRequests.editSnapshot();
    const sent =
      file.returned === true || editing?.attachments.some((item) => item.artifactId === artifactId);
    openArtifact({
      sessionId: session.sessionId,
      artifactId,
      name: fileName,
      mimeType,
      restoreFocus,
      cover:
        !sent && mimeType.startsWith("image/")
          ? (boxes, isOpen) =>
              staging.cover(async () => {
                const result = await callDaemon(props.bridge, "session.attachment.cover", {
                  attachmentId: artifactId,
                  boxes,
                });
                if (result.status === "refused") {
                  const { code, reason, detail } = result.refusal;
                  throw new Error(refusalCause(code, reason, detail));
                }
                staging.replaceFile(artifactId, result.value.attachment);
                if (isOpen()) openFile(result.value.attachment);
              })
          : undefined,
    });
  }
  const held = useReviewNotes(review?.sessionStore, review?.bridge);
  if (
    held.notes.length === 0 &&
    !held.failed &&
    files.length === 0 &&
    snapshot.pending.length === 0 &&
    snapshot.refusals.length === 0 &&
    snapshot.pickerRefusal === undefined &&
    !props.isDraggingFiles
  ) {
    return null;
  }
  return (
    <section
      className={`meridian-composer-attachments${props.isDraggingFiles ? " meridian-composer-attachments--drag" : ""}`}
      aria-label="Attachments on this message"
    >
      <ul className="meridian-composer-attachments__list">
        {files.map(({ artifactId, file }, index) => (
          <li key={artifactId}>
            <AttachmentChip
              name={
                file
                  ? attachmentName(file)
                  : retryFiles
                    ? `File ${String(index + 1)}`
                    : `Loading file ${String(index + 1)}…`
              }
              open={file?.fileName === undefined ? undefined : () => openFile(file)}
              markCount={file?.fileName === undefined ? undefined : file.markCount}
              sizeBytes={file?.sizeBytes}
              remove={() => {
                const edit = props.sessionStore?.composerRequests.editSnapshot();
                staging.unstage(
                  artifactId,
                  file?.returned === true ||
                    edit?.attachments.some((item) => item.artifactId === artifactId) === true,
                );
              }}
            />
          </li>
        ))}
        {review !== undefined && (held.notes.length > 0 || held.failed) && (
          <li>
            <ReviewNoteChip key={review.sessionStore.sessionId} composer={review} held={held} />
          </li>
        )}
        {snapshot.pending.map((pending) => (
          <li key={pending.clientStagingId}>
            <AttachmentChip
              name={pending.name}
              open={
                pending.copy === undefined
                  ? () => {
                      const column = region.current?.closest(
                        ".meridian-session-screen__conversation",
                      );
                      if (column) setPicked({ file: pending, column });
                    }
                  : undefined
              }
              sizeBytes={pending.sizeBytes}
              copying={pending.copy === undefined ? undefined : clock}
              remove={() => {
                if (picked?.file === pending) close();
                staging.discard(pending.clientStagingId);
              }}
            />
          </li>
        ))}
      </ul>
      {retryFiles && (
        <AnnouncedLine
          element="p"
          className="meridian-composer-attachment__remedy"
          words="Couldn't load file details"
          politeness="assertive"
        >
          Couldn't load file details <TryAgainButton onPress={retryFiles} />
        </AnnouncedLine>
      )}
      {picked !== undefined &&
        createPortal(
          <PickedFileReader
            key={picked.file.clientStagingId}
            bridge={props.bridge}
            staging={staging}
            file={picked.file}
            close={close}
            restoreFocus={restoreFocus}
            replace={(file) => setPicked({ file, column: picked.column })}
          />,
          picked.column,
        )}
      {snapshot.pickCount === undefined ? null : (
        <AnnouncedLine
          element="p"
          className="meridian-composer-attachment__remedy"
          words={`${String(snapshot.pickCount.attached)} of ${String(snapshot.pickCount.offered)} attached`}
          politeness="assertive"
        />
      )}
      {snapshot.refusals.map((refusal) => (
        <StagingRefusal
          key={refusal.clientStagingId}
          sessionStore={props.sessionStore}
          staging={staging}
          refusal={refusal}
        />
      ))}
      {snapshot.pickerRefusal === undefined ? null : <InlineRefusal {...snapshot.pickerRefusal} />}
    </section>
  );
}

/** One file's `<name> was not attached · <cause>` line, with `Try again` on a failed copy. */
function StagingRefusal(props: {
  readonly sessionStore?: SessionStore | undefined;
  readonly staging: ComposerStaging;
  readonly refusal: StagingRefusalLine;
}): React.JSX.Element {
  if (props.sessionStore !== undefined && props.refusal.cause.kind === "providerTakesNoFiles") {
    return <ProviderRefusal {...props} sessionStore={props.sessionStore} />;
  }
  return <RefusalLine {...props} />;
}

function ProviderRefusal(props: {
  readonly sessionStore: SessionStore;
  readonly staging: ComposerStaging;
  readonly refusal: StagingRefusalLine;
}): React.JSX.Element {
  return <RefusalLine {...props} providerName={useLeadProviderName(props.sessionStore)} />;
}

function RefusalLine(props: {
  readonly staging: ComposerStaging;
  readonly refusal: StagingRefusalLine;
  readonly providerName?: string | undefined;
}): React.JSX.Element {
  const { refusal, staging, providerName } = props;
  const cause = stagingRefusalWords(refusal.cause, providerName);
  const line = refusal.removing
    ? `Couldn't remove ${refusal.name} · ${cause}`
    : `${refusal.name} was not attached · ${cause}`;
  return (
    <AnnouncedLine
      element="p"
      className="meridian-composer-attachment__remedy"
      words={line}
      attempt={refusal}
      politeness="assertive"
    >
      {line}
      {refusal.retry === undefined && refusal.retryRemoval === undefined ? null : (
        <>
          {" "}
          <TryAgainButton
            onPress={() => {
              staging.retry(refusal.clientStagingId);
            }}
          />
        </>
      )}
    </AnnouncedLine>
  );
}
