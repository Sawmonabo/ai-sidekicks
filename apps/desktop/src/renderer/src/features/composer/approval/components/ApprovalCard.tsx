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

import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import type {
  ApprovalDecision,
  ApprovalProjectionRow,
  ApprovalResolveRequest,
  RememberedScope,
} from "@ai-sidekicks/contracts/approval";
import {
  useCallback,
  useContext,
  useId,
  useImperativeHandle,
  useRef,
  useState,
  useSyncExternalStore,
} from "react";
import { isHTMLElement } from "@floating-ui/utils/dom";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { clampedRowIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { type Refusal } from "#renderer/lib/refusal/contract.js";
import { RunningCommandsContext } from "#renderer/store/session/commands.js";
import {
  approvalAnswer,
  canApproveOnce,
  editableTarget,
  isApprovalAnswerable,
  oneTimeAnswerLabel,
} from "../offer.js";
import type { ApprovalDraft } from "../answers.js";
import { approvalSummaryLine, type ApprovalPlace } from "../summary.js";
import {
  approvalSubject,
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

import type { TerminalChoice } from "../hooks/useTerminalChoice.js";
import { TerminalPicker } from "./TerminalPicker.js";
import "./ApprovalCard.css";

/** The mounted composer owns both the visible buttons and their scope menu choices. */
export interface ComposerAnswer {
  readonly id: string;
  readonly card: HTMLElement;
  readonly choose: ApprovalAnswerPress;
}

/** One approval record, whether its answer is in flight, and how the last one was refused. */
export interface ApprovalCardProps {
  readonly ref?: React.Ref<ComposerAnswer>;
  readonly record: ApprovalProjectionRow;
  readonly unavailable?: string | undefined;
  readonly terminal?: TerminalChoice | undefined;
  readonly draft: ApprovalDraft;
  /** The position beside the heading when several approvals are waiting. */
  readonly position?: string | undefined;
  /** True while this record's own resolve call is in flight. */
  readonly isResolving: boolean;
  /** The refusal this record's last answer came back with, if any. */
  readonly refusal: Refusal | undefined;
  /** The lead card already speaks refusals mirrored into a child view. */
  readonly mirror?: React.RefObject<ComposerAnswer | null>;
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
  const { record, onResolve, draft, mirror } = props;
  useAnnounceWhenChanged(props.unavailable ?? null, "polite", {
    isReadSettlement: true,
    isStanding: mirror !== undefined,
  });
  const card = useRef<HTMLElement>(null);
  const titleId = useId();
  const actionRowRef = useRef<HTMLDivElement>(null);

  // The offer reading shared with the palette rows: a refusal that settled this request takes
  // the actions off the card and the same two rows out of the palette.
  const answerable = props.unavailable === undefined && isApprovalAnswerable(record, props.refusal);
  const [standingRefusal] = useState(props.refusal);

  const text = useSyncExternalStore(draft.subscribe, draft.read);
  const { declineReason, editedAction } = text;
  const target = answerable ? editableTarget(record) : undefined;
  const chosen = props.terminal?.chosen;
  const canApprove = canApproveOnce(text) && (!record.terminal || chosen !== undefined);
  const requestedFocus = useRef(false);

  const answer = useCallback<ApprovalAnswerPress>(
    (decision, remembered) => {
      if (mirror) {
        const owner = mirror.current;
        if (owner?.id === record.id) owner.choose(decision, remembered);
        return;
      }
      const request = approvalAnswer(record, decision, remembered, draft.read(), chosen);
      if (request !== undefined) onResolve(request);
    },
    [onResolve, record, draft, mirror, chosen],
  );

  useImperativeHandle(
    props.ref,
    (): ComposerAnswer => ({
      id: record.id,
      card: card.current!,
      choose: (decision, remembered) => {
        if (props.isResolving || !answerable) return;
        if (remembered && (remembered.kind === "project" || decision === "rejected")) {
          answer(decision, remembered);
          return;
        }
        const faces = actionRowRef.current?.querySelectorAll<HTMLButtonElement>(
          `.${APPROVAL_CARD_ACTION_CLASS}`,
        );
        const index = decision === "rejected" ? 0 : remembered ? 1 : (faces?.length ?? 0) - 1;
        faces?.[index]?.click();
      },
    }),
    [record.id, props.isResolving, answerable, answer],
  );

  // Only the view whose Decline button opened the shared line takes focus.
  const focusDeclineReason = useCallback((input: HTMLInputElement | null) => {
    if (input && requestedFocus.current) {
      requestedFocus.current = false;
      input.focus({ preventScroll: true });
    }
  }, []);

  const onActionKeyDown = useCallback((event: React.KeyboardEvent<HTMLDivElement>) => {
    const step = movementStep(event.key);
    if (step === 0) {
      return;
    }
    // The faces alone are walked; an arrow beside a face, and its open menu, keep their keys.
    const faces = [
      ...(actionRowRef.current?.querySelectorAll<HTMLElement>(
        `.${APPROVAL_CARD_ACTION_CLASS}:not(:disabled)`,
      ) ?? []),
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
      ref={card}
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
            <span className="meridian-composer-prompt__eyebrow">
              Approval{record.approvalPurpose === undefined ? null : ` · ${record.approvalPurpose}`}
            </span>
          </HoverLabel>
          {props.position === undefined ? null : (
            <span className="meridian-composer-prompt__page">{props.position}</span>
          )}
          <h3
            className="meridian-composer-prompt__title meridian-approval-card__title"
            id={titleId}
          >
            {approvalTitle(record, editedAction)}
          </h3>
          {record.state === "pending" ? null : (
            <Chip
              label={APPROVAL_STATE_LABELS[record.state]}
              tone={APPROVAL_STATE_TONES[record.state]}
            />
          )}
        </header>

        <p className="meridian-approval-card__summary">
          {approvalSummaryLine(
            record.action,
            record.terminal ? undefined : props.place,
            props.askedBy,
          )}
        </p>
        {record.reason === undefined ? null : (
          <p className="meridian-approval-card__reason">{record.reason}</p>
        )}
        {record.terminal && record.action?.kind === "tool" ? (
          <p className="meridian-approval-card__reason">{record.subject}</p>
        ) : record.action === undefined ? null : (
          <AskedAbout
            label={APPROVAL_ACTION_BLOCK_LABELS[record.action.kind]}
            targets={record.action.targets}
            editor={
              target === undefined ? undefined : (
                <TextBox
                  className="meridian-approval-card__asked-target"
                  aria-label={record.action.kind === "command" ? "Command" : "Path"}
                  aria-invalid={!canApprove}
                  spellCheck={false}
                  autoComplete="off"
                  rows={1}
                  maxRows={6}
                  readOnly={props.isResolving}
                  value={editedAction ?? target}
                  onChange={(event) => draft.correct(target, event.currentTarget.value)}
                />
              )
            }
          />
        )}

        {answerable && record.terminal && props.terminal ? (
          <TerminalPicker
            request={record.terminal}
            choice={props.terminal}
            disabled={props.isResolving}
          />
        ) : null}
        {props.children}
      </div>

      {props.unavailable && <p>{props.unavailable}</p>}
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
                  requestedFocus.current = true;
                  draft.explain("");
                  return;
                }
                answer("rejected", undefined);
              }}
              arrow={declineArrowFor(record, answer)}
            />
            {record.standingAllowOffered && record.action?.kind !== "commandInput" ? (
              <ScopedAnswer
                label={allowLabelFor(record)}
                faceClassName={`${ANSWER_FACE_CLASS} meridian-action-button--outline`}
                isDisabled={props.isResolving || editedAction !== undefined}
                onPress={() => {
                  answer("approved", ruleFor(record, "session", "allow"));
                }}
                arrow={allowArrowFor(record, answer)}
              />
            ) : null}
            <ScopedAnswer
              label={
                record.terminal
                  ? TERMINAL_ANSWERS[record.terminal.action]
                  : oneTimeAnswerLabel(record, text)
              }
              faceClassName={`${ANSWER_FACE_CLASS} meridian-accent-fill`}
              answerName="approve-once"
              isDisabled={props.isResolving || !canApprove}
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
                draft.explain(event.target.value);
              }}
              onKeyDown={(event) => {
                if (event.key !== "Enter" || event.nativeEvent.isComposing) {
                  return;
                }
                event.preventDefault();
                answer("rejected", undefined);
              }}
            />
          )}
        </div>
      ) : null}

      {!answerable || props.refusal === undefined ? null : (
        <div className="meridian-composer-approval-refusal">
          <InlineRefusal
            code="approval-answer-failed"
            detail={refusedActWords("answer request", props.refusal)}
            attempt={props.refusal}
            isStanding={mirror !== undefined || props.refusal === standingRefusal}
          />
        </div>
      )}
    </article>
  );
}

const TERMINAL_ANSWERS = {
  list: "Share details",
  read: "Share output",
  run: "Run once",
  openAndRun: "Open and run",
} satisfies Record<NonNullable<ApprovalProjectionRow["terminal"]>["action"], string>;

// The standing rule can cover a shorter prefix. The title identifies the actual command.
function approvalTitle(record: ApprovalProjectionRow, editedAction?: string): React.ReactNode {
  const action = record.action;
  if (record.terminal?.action === "list") return "Share terminal details";
  if (record.terminal?.action === "read") return "Share terminal output";
  if (action?.toolServer !== undefined)
    return (
      <>
        Run <WireFigure value={approvalSubject(record)} truncate />
      </>
    );
  if (action?.kind === "commandInput") return <InputTitle record={record} />;
  if (action?.kind === "command" && record.category === "toolExecution") {
    const command = editedAction ?? action.targets[0];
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

// The provider can reuse a call id in another run. A command name is evidence
// only when exactly one of this session's live commands matches both ids.
function InputTitle({ record }: { readonly record: ApprovalProjectionRow }): React.ReactNode {
  const commands = useContext(RunningCommandsContext);
  const { holder, toolCallId } = record;
  const matches =
    holder.kind === "run" && toolCallId !== undefined
      ? commands?.rows.filter(
          ({ command }) => command.runId === holder.runId && command.toolCallId === toolCallId,
        )
      : undefined;
  const only = matches?.length === 1 ? matches[0] : undefined;
  return only === undefined ? (
    "Send input"
  ) : (
    <>
      Send input to <WireFigure value={only.command.name} truncate />
    </>
  );
}

/**
 * What the ask is about, each target whole in its own fixed-width run, under its label where its
 * kind has one.
 */
function AskedAbout(props: {
  readonly label: string | undefined;
  readonly targets: readonly string[];
  readonly editor: React.JSX.Element | undefined;
}): React.JSX.Element {
  return (
    <section className="meridian-approval-card__asked" aria-label={props.label}>
      {props.label === undefined ? null : (
        <span className="meridian-approval-card__asked-label">{props.label}</span>
      )}
      <div className="meridian-approval-card__asked-targets">
        {props.targets.map((target, index) =>
          props.editor && index === props.targets.length - 1 ? (
            <div key={index}>{props.editor}</div>
          ) : (
            // A file change may name the same path twice; the order is the only stable key.
            <pre className="meridian-approval-card__asked-target" key={index}>
              {target}
            </pre>
          ),
        )}
      </div>
    </section>
  );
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
  return `Always allow ${approvalSubject(record)} ${RULE_SCOPE_LABELS.session}`;
}

/**
 * `Decline`'s arrow, on a network ask only: a host is the one subject a refusal is kept for, for
 * the session or, where a project rule may be written, for the project.
 */
function declineArrowFor(
  record: ApprovalProjectionRow,
  answer: ApprovalAnswerPress,
): ScopedAnswerArrow | undefined {
  if (record.category !== "networkAccess" || !record.standingAllowOffered) {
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
          record.action?.toolServer !== undefined
            ? `Always allow ${approvalSubject(record)} in ${RULE_SCOPE_LABELS.project}`
            : record.projectCommandPrefix === undefined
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
