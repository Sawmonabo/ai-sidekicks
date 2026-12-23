// The composer's attachment strip: one chip per staged file, its name and size as the daemon found
// them and its own `×`, a chip for each file still copying whose size slot reads `Copying…` past
// the short delay, a pick of several files that was not taken whole saying how many were, and one
// line per file that was not staged. Present only while something is staged, copying or refused,
// so the composer carries no standing tray.

import type { MessageAttachmentSummary } from "@ai-sidekicks/contracts/artifacts/attachment-reference";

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
  type ComposerStagingSnapshot,
  type StagingRefusalLine,
} from "../staging.js";

import "./ComposerAttachmentStrip.css";

/** What the strip draws: the held draft's staged files and the staging beside them. */
export interface ComposerAttachmentStripProps {
  readonly sessionStore?: SessionStore | undefined;
  readonly review?: ComposerProps | undefined;
  readonly files: readonly MessageAttachmentSummary[];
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
  const { files, snapshot, staging, review } = props;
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
        {files.map((file) => (
          <li key={file.artifactId}>
            <AttachmentChip
              name={attachmentName(file)}
              markCount={file.fileName === undefined ? undefined : file.markCount}
              sizeBytes={file.sizeBytes}
              remove={() => {
                const edit = props.sessionStore?.composerRequests.editSnapshot();
                staging.unstage(
                  file.artifactId,
                  edit?.attachments.some((item) => item.artifactId === file.artifactId) === true,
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
              sizeBytes={pending.sizeBytes}
              copying={pending.copy === undefined ? undefined : clock}
              remove={
                pending.copy === undefined
                  ? () => staging.discard(pending.clientStagingId)
                  : undefined
              }
            />
          </li>
        ))}
      </ul>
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
  const line = `${refusal.name} was not attached · ${stagingRefusalWords(refusal.cause, providerName)}`;
  return (
    <AnnouncedLine
      element="p"
      className="meridian-composer-attachment__remedy"
      words={line}
      politeness="assertive"
    >
      {line}
      {refusal.retry === undefined ? null : (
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
