// One approval, one card, three answers in a fixed order: `Decline`, `Always allow <subject> this
// session` and `Approve once`, the primary last. The middle answer is the rule: its face remembers
// it for this session and its arrow for the whole project, and it is absent where the ask may not
// carry a standing allow. On a network ask `Decline` carries an arrow that blocks the host for the
// session. `Approve once` and a plain `Decline` send no `rememberedScope`. The answer names no
// scope, so the daemon applies the one the ask was raised with. The faces are a `toolbar` walked
// with the left and right arrows, which do not scroll the page. The first press on a plain
// `Decline` opens one optional `why not` line under the faces; a second press, or Enter in the
// line, declines with what is typed there, and every decline sends that line while it is open.
// Under the title stand the summary line, the provider's own reason line when the ask carries one,
// and what it asks about in a fixed-width block; each keeps every word, wrapping rather than cut.

import type {
  ApprovalDecision,
  ApprovalProjectionRow,
  ApprovalResolveRequest,
  RememberedScope,
} from "@ai-sidekicks/contracts/approval";
import { useCallback, useId, useRef, useState } from "react";
import { isHTMLElement } from "@floating-ui/utils/dom";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { clampedRowIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { approvalAnswer, isApprovalAnswerable } from "../offer.js";
import { approvalSummaryLine, type ApprovalPlace } from "../summary.js";
import {
  APPROVAL_ACTION_BLOCK_LABELS,
  APPROVAL_CATEGORY_LABELS,
  APPROVAL_STATE_LABELS,
  RULE_SCOPE_LABELS,
} from "#renderer/lib/approval-vocabulary.js";
import { APPROVAL_STATE_TONES } from "../state-tones.js";
import {
  APPROVAL_CARD_ACTION_CLASS,
  ScopedAnswer,
  type ScopedAnswerArrow,
} from "./ScopedAnswer.js";

import "./ApprovalCard.css";

/** One approval record, whether its answer is in flight, and how the last one was refused. */
export interface ApprovalCardProps {
  readonly record: ApprovalProjectionRow;
  /** The position beside the heading when several approvals are waiting. */
  readonly position?: string | undefined;
  /** True while this record's own resolve call is in flight. */
  readonly isResolving: boolean;
  /** The refusal this record's last answer came back with, if any. */
  readonly refusal: Refusal | undefined;
  readonly onResolve: (request: ApprovalResolveRequest) => void;
  /** Where the ask acts; absent for a session with no worktree, which drops the place. */
  readonly place?: ApprovalPlace | undefined;
  /** Who asked, given only when it is not the session's own agent. */
  readonly askedBy?: string | undefined;
  /**
   * Extra body between the header and the action row, where a provider's permission ask is
   * framed.
   */
  readonly children?: React.ReactNode;
}

/**
 * The attribute a card carries its record's id on; the card writes it and
 * {@link findApprovalCardAction} reads it.
 */
const APPROVAL_CARD_ID_ATTRIBUTE = "data-approval-id";

/** The attribute naming which answer a face gives; `Approve once` is where arriving focus lands. */
const APPROVAL_ANSWER_ATTRIBUTE = "data-approval-answer";

/** The faces' shared size; each adds its own look. */
const ANSWER_FACE_CLASS = "meridian-action-button meridian-action-button--compact";

/** `Decline`'s look: an outline marked red. */
const DECLINE_FACE_CLASS = "meridian-action-button--outline meridian-action-button--destructive";

/**
 * The `Approve once` action of the card for `approvalRequestId`, or `undefined`. The id is
 * compared as a string, never interpolated into a selector, because it is a wire value.
 */
export function findApprovalCardAction(
  root: ParentNode,
  approvalRequestId: string,
): HTMLElement | undefined {
  for (const card of root.querySelectorAll(`[${APPROVAL_CARD_ID_ATTRIBUTE}]`)) {
    if (card.getAttribute(APPROVAL_CARD_ID_ATTRIBUTE) !== approvalRequestId) {
      continue;
    }
    const action = card.querySelector(`[${APPROVAL_ANSWER_ATTRIBUTE}="approve-once"]`);
    return isHTMLElement(action) ? action : undefined;
  }
  return undefined;
}

/** One approval request: what it asks for, its state, and the controls that answer it. */
export function ApprovalCard(props: ApprovalCardProps): React.JSX.Element {
  const { record, onResolve } = props;
  const titleId = useId();
  const actionRowRef = useRef<HTMLDivElement>(null);

  // The offer reading shared with the palette rows: a refusal that settled this request takes
  // the actions off the card and the same two rows out of the palette.
  const answerable = isApprovalAnswerable(record, props.refusal);

  // The `why not` line's text and the ask it was opened on; the line is closed for any other ask,
  // so a card that moves on to the next ask never sends the last one's words.
  const [openReason, setOpenReason] = useState<DeclineReasonLine | undefined>(undefined);
  const declineReason = openReason?.approvalId === record.id ? openReason.text : undefined;
  const setDeclineReason = (text: string): void => {
    setOpenReason({ approvalId: record.id, text });
  };

  const answer = useCallback<ApprovalAnswerPress>(
    (decision, remembered) => {
      onResolve(
        approvalAnswer(
          record,
          decision,
          remembered,
          decision === "rejected" ? declineReason : undefined,
        ),
      );
    },
    [onResolve, record, declineReason],
  );

  // Focused once, as the line opens, without scrolling the conversation.
  const focusDeclineReason = useCallback((input: HTMLInputElement | null) => {
    input?.focus({ preventScroll: true });
  }, []);

  const onActionKeyDown = useCallback((event: React.KeyboardEvent<HTMLDivElement>) => {
    const step = movementStep(event.key);
    if (step === 0) {
      return;
    }
    // The faces alone are walked; an arrow beside a face, and its open menu, keep their keys.
    const faces = [
      ...(actionRowRef.current?.querySelectorAll<HTMLElement>(`.${APPROVAL_CARD_ACTION_CLASS}`) ??
        []),
    ];
    const focusedAt = faces.findIndex((face) => face === face.ownerDocument.activeElement);
    if (focusedAt < 0) {
      return;
    }
    // An arrow in a toolbar is a movement; letting it also scroll would move the row away.
    event.preventDefault();
    // The walk stops at each end rather than wrapping around.
    const next = faces[clampedRowIndex(focusedAt + step, faces.length)];
    next?.focus();
  }, []);

  return (
    <article
      className="meridian-composer-prompt meridian-approval-card"
      aria-labelledby={titleId}
      // A JSX attribute name is syntax, so this spells out `APPROVAL_CARD_ID_ATTRIBUTE`.
      data-approval-id={record.id}
    >
      <div className="meridian-approval-card__details">
        <header className="meridian-composer-prompt__heading">
          <HoverLabel
            text={record.state === "pending" ? APPROVAL_STATE_LABELS[record.state] : undefined}
            textRole="description"
          >
            <span className="meridian-composer-prompt__eyebrow">Approval</span>
          </HoverLabel>
          {props.position === undefined ? null : (
            <span className="meridian-composer-prompt__page">{props.position}</span>
          )}
          <h3
            className="meridian-composer-prompt__title meridian-approval-card__title"
            id={titleId}
          >
            {approvalTitle(record)}
          </h3>
          {record.state === "pending" ? null : (
            <Chip
              label={APPROVAL_STATE_LABELS[record.state]}
              tone={APPROVAL_STATE_TONES[record.state]}
            />
          )}
        </header>

        <p className="meridian-approval-card__summary">
          {approvalSummaryLine(record.action, props.place, props.askedBy)}
        </p>
        {record.reason === undefined ? null : (
          <p className="meridian-approval-card__reason">{record.reason}</p>
        )}
        {record.action === undefined ? null : (
          <AskedAbout
            label={APPROVAL_ACTION_BLOCK_LABELS[record.action.kind]}
            targets={record.action.targets}
          />
        )}

        {props.children}
      </div>

      {answerable ? (
        <div className="meridian-approval-card__answer">
          <div
            className="meridian-approval-card__actions"
            ref={actionRowRef}
            role="toolbar"
            aria-label="Answer this request"
            aria-orientation="horizontal"
            onKeyDown={onActionKeyDown}
          >
            <ScopedAnswer
              label="Decline"
              faceClassName={`${ANSWER_FACE_CLASS} ${DECLINE_FACE_CLASS}`}
              isDisabled={props.isResolving}
              onPress={() => {
                if (declineReason === undefined) {
                  setDeclineReason("");
                  return;
                }
                answer("rejected", undefined);
              }}
              arrow={declineArrowFor(record, answer)}
            />
            {record.standingAllowOffered ? (
              <ScopedAnswer
                label={allowLabelFor(record)}
                faceClassName={`${ANSWER_FACE_CLASS} meridian-action-button--outline`}
                isDisabled={props.isResolving}
                onPress={() => {
                  answer("approved", ruleFor(record, "session", "allow"));
                }}
                arrow={allowArrowFor(record, answer)}
              />
            ) : null}
            <ScopedAnswer
              label="Approve once"
              faceClassName={`${ANSWER_FACE_CLASS} meridian-accent-fill`}
              answerName="approve-once"
              isDisabled={props.isResolving}
              onPress={() => {
                answer("approved", undefined);
              }}
            />
          </div>
          {declineReason === undefined ? null : (
            <input
              ref={focusDeclineReason}
              type="text"
              className="meridian-form__input meridian-approval-card__decline-reason"
              placeholder="why not"
              aria-label="why not"
              autoComplete="off"
              spellCheck={false}
              value={declineReason}
              disabled={props.isResolving}
              onChange={(event) => {
                setDeclineReason(event.target.value);
              }}
              onKeyDown={(event) => {
                if (event.key !== "Enter") {
                  return;
                }
                event.preventDefault();
                answer("rejected", undefined);
              }}
            />
          )}
        </div>
      ) : null}

      {props.refusal === undefined ? null : (
        <div className="meridian-composer-approval-refusal">
          <InlineRefusal
            code="approval-answer-failed"
            detail={refusedActWords("answer request", props.refusal)}
            attempt={props.refusal}
          />
        </div>
      )}
    </article>
  );
}

// The standing rule can cover a shorter prefix. The title identifies the actual command.
function approvalTitle(record: ApprovalProjectionRow): React.ReactNode {
  const action = record.action;
  if (action?.kind === "command" && record.category === "toolExecution") {
    const command = action.targets[0];
    if (command !== undefined)
      return (
        <>
          Run <WireFigure value={command} truncate />
        </>
      );
  }
  if (action?.kind === "network")
    return (
      <>
        Reach <WireFigure value={record.subject} truncate />
      </>
    );
  return APPROVAL_CATEGORY_LABELS[record.category];
}

/**
 * What the ask is about, each target whole in its own fixed-width run, under its label where its
 * kind has one.
 */
function AskedAbout(props: {
  readonly label: string | undefined;
  readonly targets: readonly string[];
}): React.JSX.Element {
  return (
    <section className="meridian-approval-card__asked" aria-label={props.label}>
      {props.label === undefined ? null : (
        <span className="meridian-approval-card__asked-label">{props.label}</span>
      )}
      <div className="meridian-approval-card__asked-targets">
        {props.targets.map((target, index) => (
          // A file change may name the same path twice; the order is the only stable key.
          <pre className="meridian-approval-card__asked-target" key={index}>
            {target}
          </pre>
        ))}
      </div>
    </section>
  );
}

/** The open `why not` line: the ask it belongs to and what is typed in it. */
interface DeclineReasonLine {
  readonly approvalId: string;
  readonly text: string;
}

/** One press of the card: a decision and the rule it makes, if any. */
type ApprovalAnswerPress = (
  decision: ApprovalDecision,
  remembered: RememberedScope | undefined,
) => void;

/** The rule a press makes on the ask's own subject. */
function ruleFor(
  record: ApprovalProjectionRow,
  kind: RememberedScope["kind"],
  sense: RememberedScope["sense"],
): RememberedScope {
  const pattern =
    kind === "project" ? (record.projectCommandPrefix ?? record.subject) : record.subject;
  return { kind, pattern, sense };
}

function allowLabelFor(record: ApprovalProjectionRow): string {
  return `Always allow ${record.subject} ${RULE_SCOPE_LABELS.session}`;
}

/**
 * `Decline`'s arrow, on a network ask only: a host is the one subject a refusal is kept for, for
 * the session or, where a project rule may be written, for the project.
 */
function declineArrowFor(
  record: ApprovalProjectionRow,
  answer: ApprovalAnswerPress,
): ScopedAnswerArrow | undefined {
  if (record.category !== "networkAccess") {
    return undefined;
  }
  return {
    label: "Other ways to decline",
    rows: [
      {
        label: `Block ${record.subject} ${RULE_SCOPE_LABELS.session}`,
        isFacePress: false,
        onPress: () => {
          answer("rejected", ruleFor(record, "session", "block"));
        },
      },
      ...(record.projectScopeOffered
        ? [
            {
              label: `Block ${record.subject} in ${RULE_SCOPE_LABELS.project}`,
              isFacePress: false,
              onPress: () => {
                answer("rejected", ruleFor(record, "project", "block"));
              },
            },
          ]
        : []),
    ],
  };
}

/** The standing allow's arrow, where the rule may also be written for the whole project. */
function allowArrowFor(
  record: ApprovalProjectionRow,
  answer: ApprovalAnswerPress,
): ScopedAnswerArrow | undefined {
  if (!record.projectScopeOffered) {
    return undefined;
  }
  return {
    label: "Other scopes for this rule",
    rows: [
      {
        label: allowLabelFor(record),
        isFacePress: true,
        onPress: () => {
          answer("approved", ruleFor(record, "session", "allow"));
        },
      },
      {
        label:
          record.projectCommandPrefix === undefined
            ? `Always in ${RULE_SCOPE_LABELS.project}`
            : `Always allow commands starting with ${record.projectCommandPrefix} in ${RULE_SCOPE_LABELS.project}`,
        isFacePress: false,
        onPress: () => {
          answer("approved", ruleFor(record, "project", "allow"));
        },
      },
    ],
  };
}

/** The left and right arrows, and nothing else. `0` means this key is not ours. */
function movementStep(key: string): number {
  if (key === "ArrowRight") {
    return 1;
  }
  if (key === "ArrowLeft") {
    return -1;
  }
  return 0;
}
