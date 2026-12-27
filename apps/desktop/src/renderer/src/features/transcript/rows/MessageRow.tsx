// User messages carry their actions beneath the bubble. A reply has one foot after its last
// text block. Reasoning keeps its Copy even when only the newest lines are shown.

import "./MessageRow.css";

import { useCallback, useContext, useMemo, useState } from "react";

import type { UserMessageSentPayload } from "@ai-sidekicks/contracts/run/queue";

import { readWireString } from "#renderer/lib/wire/strings.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { MessageFiles } from "../queue/components/MessageFiles.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type { OutputOpening } from "./bodies/OutputHeightCut.js";
import { FullBodyReadsContext } from "./full-body-reads.js";
import { useDrawnLineCount } from "./hooks/useDrawnLineCount.js";
import { type CopyFlavor } from "#renderer/components/Markdown/drawn-text.js";
import { TranscriptRowLayout } from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { type InlineCardProps } from "#renderer/registries/inline-cards/registry.js";
import { type RowKindDescriptor } from "./kind.js";
import type { TranscriptCardProps } from "./card-props.js";
import { InlineCards } from "./InlineCards.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { MarkdownFirstDrawContext } from "./bodies/markdown-first-draw.js";
import { MessageContent } from "./bodies/MessageContent.js";
import { PreparedMarkdown } from "./bodies/PreparedMarkdown.js";
import { UserMessageBubble } from "./UserMessageBubble.js";
import { messageFileLabels, userMessageTextOf } from "./user-message.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { replyClipboardContent } from "../copy/clipboard-flavors.js";
import { COPY_FLAVOR_ATTRIBUTE } from "../copy/conversation-selection.js";
import { replyCopyFlavorOf } from "../copy/drawn-reply-text.js";
import { useReplyText } from "../copy/hooks/useReplyText.js";
import { joinIntoPieces, piecedTextOf } from "#renderer/lib/text/pieces.js";
import { publishedTextOf, type PublishedText } from "#renderer/lib/text/published.js";

/** What a mount hands a message card, beyond the row itself. */
export interface MessageRowProps extends TranscriptCardProps {
  /** The row's kind, as the dispatcher classified it: one of the three message kinds. */
  readonly rowKind: RowKindDescriptor;
  /** The inline cards this message carries, handed down rather than derived from the payload. */
  readonly inlineCards?: readonly InlineCardProps[] | undefined;
  /**
   * The edit affordance, or `undefined` when there is none. Required-with-undefined rather than
   * optional, so a mount that forgot it fails to compile instead of reading as a deliberate none.
   */
  readonly editControl: React.ReactNode | undefined;
  /** The prompt under the actions. */
  readonly notice?: React.ReactNode;
  /** The editing summary shown in place of the original message. */
  readonly editingSummary?: React.ReactNode;
  readonly isDimmed?: boolean;
  readonly outputOpening?: OutputOpening;
  /**
   * The reasoning row's body, composed by the mount. Required-with-undefined on the same terms:
   * a missing one would fall back to the machine body and report a policy redaction as an
   * unreadable one.
   */
  readonly thinkingRow: React.ReactNode | undefined;
  /**
   * A person's message the agent has not taken yet: drawn as an outline, with its grip at its
   * left, its lines under the words and its acts in place of the edit control. Absent on every
   * other row.
   */
  readonly waiting?: WaitingMessageFace | undefined;
}

/** What a waiting message draws beyond its words. */
export interface WaitingMessageFace {
  /** The line under the words, or `null` when there is none. */
  readonly notice: React.ReactNode;
  /** The acts on the message, revealed as a delivered message's actions are. */
  readonly controls: React.ReactNode;
  /** The grip that moves it, at its left and level with its first line, revealed with its acts. */
  readonly grip: React.ReactNode;
  /** Whether its words are in the draft to edit, so the row holds its place with `Editing…`. */
  readonly isEditing: boolean;
  /** Registers the card a drag moves within the waiting stack. */
  readonly cardRef: (element: HTMLElement | null) => void;
}

/** One conversational row with its own body, cards and actions. */
export function MessageRow(props: MessageRowProps): React.JSX.Element {
  const rowKind = props.rowKind;
  const isUser = rowKind.kind === "user-message";
  const isReply = rowKind.kind === "agent-message";
  const payload = projectedPayload(props.row);
  const assistantMediaType = readWireString(payload["contentType"]);
  // The text a Copy takes, as a handle: a person's message is read through one made once per
  // string, a stored reply through its packed holder, and the whole text is built only when Copy is
  // pressed.
  const userMessage = isUser ? userMessageTextOf(props.row) : undefined;
  const fileMentions = useMemo(
    () => (isUser ? messageFileLabels(props.row) : undefined),
    [isUser, props.row],
  );
  const userMessageText = useMemo(
    () => (userMessage === undefined ? undefined : publishedTextOf(userMessage)),
    [userMessage],
  );
  const storedReplyText =
    props.row.content?.status === "available" ? props.row.content.body : undefined;
  const copyText: PublishedText | undefined = isUser
    ? userMessageText
    : rowKind.kind === "thinking"
      ? (storedReplyText ?? props.liveText)
      : (props.liveText ?? storedReplyText);
  // A reply drawn as markdown copies as markdown with a formatted flavor beside it; the person's
  // own message, and a reply drawn as text, copy as plain text and nothing else.
  const copyFlavor: CopyFlavor =
    isReply && copyText !== undefined ? replyCopyFlavorOf(copyText, assistantMediaType) : "text";
  // A reply's time and Copy sit in its foot, on its last row, and Copy takes every row of the
  // reply, as markdown when any row is drawn as prose. The foot is drawn once the reply has drawn
  // text, so a time never stands over an empty answer, and both stay for the rest of the turn:
  // prose counts once its body has drawn its first tree. The time stands at rest and only the
  // Copy waits for a hover or focus.
  const [hasDrawnMarkdown, setHasDrawnMarkdown] = useState(false);
  const reportMarkdownDrawn = useCallback(() => {
    setHasDrawnMarkdown(true);
  }, []);
  const hasDrawnText = copyFlavor !== "markdown" || hasDrawnMarkdown;
  const replyText = useReplyText(
    props.replyRowIds ?? NO_REPLY_ROWS,
    props.row.id,
    isReply && copyText !== undefined && hasDrawnText
      ? { text: copyText, flavor: copyFlavor }
      : undefined,
  );
  const fullBodyReads = useContext(FullBodyReadsContext);
  const needsReasoningRead = rowKind.kind === "thinking" && props.row.content?.status === "large";
  const clipboardCopy = useClipboardCopy(() => {
    if (needsReasoningRead && fullBodyReads !== undefined) {
      return fullBodyReads.readFullBody(props.row.id).then((reply) => {
        if (reply.status === "refused") throw new RefusalError(reply.refusal);
        if (reply.value.status === "unavailable") throw new Error("Couldn't read reasoning");
        return { text: piecedTextOf(reply.value.body) };
      });
    }
    if (!isReply) {
      return copyText === undefined ? { text: "" } : { text: joinIntoPieces(copyText.chunks()) };
    }
    const wholeReply = replyText.read();
    return replyText.flavor === "markdown"
      ? replyClipboardContent(wholeReply)
      : { text: wholeReply };
  });
  const hasCopy = isReply
    ? replyText.hasText
    : (copyText?.length ?? 0) > 0 || (needsReasoningRead && fullBodyReads !== undefined);
  const copyButton = <CopyButton look="action" label="Copy" clipboardCopy={clipboardCopy} />;
  const copyControl = !hasCopy ? undefined : isReply ? (
    <span className="meridian-transcript-row-layout__revealed">{copyButton}</span>
  ) : (
    copyButton
  );
  const waiting = isUser ? props.waiting : undefined;
  const userControl = waiting === undefined ? props.editControl : waiting.controls;
  const footer =
    isUser && userControl !== undefined ? (
      <>
        {copyControl}
        {userControl}
      </>
    ) : (
      copyControl
    );

  // Even an edit or a file-only send needs a selection boundary, so time and notices stay out.
  const hasUserBody =
    props.editingSummary === undefined && (waiting?.isEditing || Boolean(userMessage));
  const body = (
    <div className="meridian-message-card__body" {...{ [COPY_FLAVOR_ATTRIBUTE]: copyFlavor }}>
      {isUser && !hasUserBody ? null : waiting?.isEditing ? (
        <p className="meridian-message-card__editing">Editing…</p>
      ) : isUser ? (
        <UserMessageBody
          fileMentions={fileMentions}
          sourceId={props.row.id}
          footnotes={props.footnotes}
          opening={props.outputOpening}
        />
      ) : rowKind.kind === "thinking" ? (
        props.thinkingRow
      ) : (
        <MarkdownFirstDrawContext.Provider value={reportMarkdownDrawn}>
          <MessageContent
            content={props.row.content}
            liveText={props.liveText}
            contentType={assistantMediaType}
            sourceId={props.row.id}
            footnotes={props.footnotes}
            label={rowKind.label}
            holdRowInPlace={props.holdRowInPlace}
          />
        </MarkdownFirstDrawContext.Provider>
      )}
    </div>
  );
  return (
    <TranscriptRowLayout
      occurredAtIso={props.row.timestamp}
      authorLabel={isUser ? "You" : rowKind.label}
      footer={footer}
      timePlacement={isUser ? "footer-end" : isReply && replyText.hasText ? "footer" : "none"}
      footerVisibility={isReply ? "always" : "on-hover"}
      afterFooter={props.notice}
    >
      <div
        ref={waiting?.cardRef}
        className={
          `meridian-message-card meridian-message-card--${rowKind.kind}` +
          (waiting === undefined ? "" : " meridian-message-card--waiting") +
          (isReply && payload["origin"] === "voice" ? " meridian-message-card--voice" : "") +
          (props.isDimmed ? " meridian-message-card--dimmed" : "")
        }
      >
        {isUser ? (
          <UserMessageBubble
            isWaiting={waiting !== undefined}
            grip={waiting?.grip}
            files={
              waiting !== undefined ? (
                waiting.notice
              ) : props.editingSummary !== undefined ? null : (
                <MessageFiles
                  sessionId={props.row.sessionId}
                  attachments={payload["attachments"] as UserMessageSentPayload["attachments"]}
                />
              )
            }
          >
            {hasUserBody ? body : props.editingSummary}
          </UserMessageBubble>
        ) : (
          body
        )}
        {isUser && !hasUserBody ? body : null}
        <InlineCards cards={props.inlineCards ?? []} rowKey={props.row.id} />
      </div>
    </TranscriptRowLayout>
  );
}

/** The rows of no reply, for a message row that carries no reply's foot. */
const NO_REPLY_ROWS: readonly string[] = [];

function UserMessageBody(props: {
  readonly fileMentions: ReturnType<typeof messageFileLabels>;
  readonly sourceId: string;
  readonly footnotes: MessageRowProps["footnotes"];
  readonly opening: OutputOpening | undefined;
}): React.JSX.Element {
  const canClip = props.opening?.isOpened === false;
  const { contentRef, lineCount } = useDrawnLineCount(canClip, MESSAGE_LINE_LIMIT);
  const isClipped = canClip && lineCount > 0;
  return (
    <>
      <div
        style={
          canClip
            ? { maxBlockSize: String(MESSAGE_LINE_LIMIT) + "lh", overflow: "clip" }
            : undefined
        }
      >
        <div ref={contentRef}>
          <PreparedMarkdown
            fileMentions={props.fileMentions}
            sourceId={props.sourceId}
            footnotes={props.footnotes}
            offersBlockCopy={false}
          />
        </div>
      </div>
      {isClipped ? (
        <button
          className="meridian-link-button meridian-message-card__show-all"
          type="button"
          onClick={props.opening?.open}
        >
          Show all {formatCount(lineCount)} lines
        </button>
      ) : null}
    </>
  );
}

// Use the bubble's own line height so the cut moves with the reader's text size.
const MESSAGE_LINE_LIMIT = 12;
