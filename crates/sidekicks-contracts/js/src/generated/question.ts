// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Open questions, their answers and the last workflow receipt in a session.

import type { WireInstant } from "./internal/wire-scalars.js";
import type { Sha256Hex } from "./release-manifest.js";
import type { RunId } from "./run/id.js";
import type { SessionId } from "./session/id.js";
import type { DeviceId } from "./trust-statement.js";
import type { WorkflowRunId } from "./workflow/run/id.js";
import type { WorkflowStepKey } from "./workflow/run/step/record.js";

/** Maximum displayed cards whose answers can be recovered together after a stream gap. */
export const CARD_ANSWER_PAGE_SIZE = 128 as const;

/**
 * The daemon-minted id of one question record.
 */
export type QuestionId = string & { readonly __brand: "QuestionId" };
/**
 * The kind of answer a question takes, as its provider sent it: a pick among its options, typed
 * text, a number, a whole number or a yes-or-no. Only a tool server's or a workflow form wait's
 * field is a whole number or a yes-or-no, where its schema types the field so; a workflow reply
 * wait's page and a path question are text.
 */
export type QuestionKind = "choice" | "text" | "number" | "integer" | "flag" | "url";
/**
 * The answer a form field starts from, as the form declared it: the label of the option it
 * preselects (several labels on a field of several picks), or a typed field's value in its own
 * type.
 */
export type QuestionDefault = string | number | boolean | string[];
/**
 * Where a run's question record stands when it is written: open, answerable at once; or waiting
 * for its run, asked while the run was not running, which the card shows greyed under the line
 * `Waiting for the run` until `question.opened` makes it answerable, in the order its run's
 * questions came.
 */
export type QuestionAskedState = "open" | "waitingForRun";
/**
 * The `question.asked` payload: exactly one of `runId` and `waitId` names what is waiting.
 */
export type QuestionAskedPayload =
  | {
      /**
       * The question.
       */
      questionId: QuestionId;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * The run that waits.
       */
      runId: RunId;
      /**
       * Whether the question is answerable at once or waits for its run.
       */
      state: QuestionAskedState;
      /**
       * The provider's own id of the request the question came on, by which a request the
       * provider sends again after the daemon's restart finds its record; absent where the id
       * is longer than a provider handle.
       */
      providerRequestId?: string;
      /**
       * The digest of the provider's ordered answer keys and choice mappings.
       * Recovery compares it alongside the displayed questions.
       */
      answerMappingDigest?: Sha256Hex;
      /**
       * Only a workflow step's question names a wait.
       */
      waitId?: never;
      /**
       * Only a workflow form wait's question carries its fields' schema.
       */
      formSchema?: never;
      /**
       * A tool server's form or browser request can be declined or canceled.
       * An absent flag reads false.
       */
      isToolServerForm?: boolean;
      /**
       * False only on a question the agent does not wait for: its run keeps running, no card
       * of its own is raised, and the admission of the queued message naming it as
       * `answersQuestionId` marks it answered.
       */
      isAgentWaiting: boolean;
      /**
       * Every question of the record in page order, so a rebuilt card pages through them
       * with no further read.
       *
       * @minItems 1
       */
      questions: [QuestionPrompt, ...QuestionPrompt[]];
    }
  | {
      /**
       * The question.
       */
      questionId: QuestionId;
      /**
       * The session.
       */
      sessionId: SessionId;
      /**
       * Only an agent's or a tool server's question names a run.
       */
      runId?: never;
      /**
       * A workflow wait has no provider answer mapping.
       */
      answerMappingDigest?: never;
      /**
       * The workflow wait.
       */
      waitId: string;
      /**
       * Only a run's question can wait for its run; a workflow wait's is open at once.
       */
      state?: never;
      /**
       * A form wait's fields as a JSON Schema, by which its answers go back keyed by each
       * field's id; absent on a reply wait.
       */
      formSchema?: {
        [k: string]: unknown | undefined;
      };
      /**
       * The form's execution, for the same draft, folder picks and submission in either view.
       */
      formStep?: WorkflowStepKey;
      /**
       * Only a run's question is a tool server's form.
       */
      isToolServerForm?: never;
      /**
       * False only on a question the agent does not wait for: its run keeps running, no card
       * of its own is raised, and the admission of the queued message naming it as
       * `answersQuestionId` marks it answered.
       */
      isAgentWaiting: boolean;
      /**
       * Every question of the record in page order, so a rebuilt card pages through them
       * with no further read.
       *
       * @minItems 1
       */
      questions: [QuestionPrompt, ...QuestionPrompt[]];
    };
/**
 * Why an open question ended unanswered: its turn was interrupted, its provider withdrew the
 * request, its run ended, a restart of the background service among the ways a run ends, or the
 * person closed a tool server's form.
 */
export type QuestionCanceledReason =
  | "interrupted"
  | "withdrawn"
  | "runEnded"
  | "declined"
  | "canceled";
/**
 * How a workflow wait's question was settled: answered, timed out at its step's own `Timeout`, or
 * ended unanswered by its run's end or its branch's cancel.
 */
export type QuestionWaitOutcome = "answered" | "timedOut" | "ended";
/**
 * Each question takes one answer. A multi-select may combine picks and free text.
 */
export type QuestionAnswer =
  | {
      kind: "picked";
      /**
       * Their labels.
       *
       * @minItems 1
       */
      labels: [string, ...string[]];
      /**
       * A further answer on an open multi-select, after the picked labels.
       */
      text?: string;
    }
  | {
      kind: "typed";
      /**
       * The text.
       */
      text: string;
    }
  | {
      kind: "secret";
      /**
       * The secret.
       */
      value: string;
    }
  | {
      kind: "path";
      /**
       * The folder's path.
       */
      path: string;
    }
  | {
      kind: "skipped";
    };
/**
 * The reason an answer failed validation against its question.
 */
export type QuestionAnswerInvalidReason =
  | "secretOnPlain"
  | "pathOnPlain"
  | "labelNotOffered"
  | "severalOnSingle"
  | "textOnChoice"
  | "notANumber"
  | "notAWholeNumber"
  | "notAFlag"
  | "skipOnRequired"
  | "fieldValueInvalid";
/**
 * How a person closes a tool server's form unanswered: `Decline`, or `Cancel` and Esc. Its server
 * is sent `decline` or `cancel` with no content, and the turn keeps running.
 */
export type QuestionClose = "declined" | "canceled";
/**
 * `question.resolve`: the request either answers every question of the record or closes a tool
 * server's form unanswered.
 */
export type QuestionResolveRequest =
  | {
      /**
       * The question.
       */
      questionId: QuestionId;
      /**
       * The answers.
       *
       * @minItems 1
       */
      answers: [QuestionAnswer, ...QuestionAnswer[]];
      /**
       * Only a close names how the form closed.
       */
      close?: never;
    }
  | {
      /**
       * The question.
       */
      questionId: QuestionId;
      /**
       * Only an answer carries answers.
       */
      answers?: never;
      /**
       * How the person closed the form.
       */
      close: QuestionClose;
    };
/**
 * The state `question.resolve` replies with: the record answered or ended unanswered, or the
 * reply kept for the tool server's next ask.
 */
export type QuestionResolveState = "answered" | "canceled" | "kept";
/**
 * Where the card's id is recorded in the session log.
 */
export type AnswerCardKind = "approval" | "question" | "wait" | "plan";
/**
 * The latest workflow receipt, cleared by another card or the person's next message.
 */
export type QuestionReceipt =
  | {
      kind: "wait";
      /**
       * The wait whose card this replaces.
       */
      waitId: string;
      /**
       * How the wait ended.
       */
      outcome: QuestionWaitOutcome;
      /**
       * When the wait ended.
       */
      at: WireInstant;
    }
  | {
      kind: "chain";
      /**
       * The first run.
       */
      workflowRunId: WorkflowRunId;
    };

/**
 * One option row; `preview` is present only where the provider attached one to the option.
 */
export interface QuestionOption {
  /**
   * The option's label.
   */
  label: string;
  /**
   * What it means.
   */
  description?: string;
  /**
   * What picking it would look like.
   */
  preview?: string;
}
/**
 * One question of the record, one page of the card. A secret question takes a masked answer and
 * has no option rows; a path question takes a folder picked with the platform's chooser, has no
 * option rows, is not secret and is of the text kind; only a number question carries a range, a
 * step or a unit, and its smallest number is at most its largest; a question with option rows
 * starts from its own options, which the schema states as `defaultAmongOptions`.
 */
export interface QuestionPrompt {
  /**
   * The agent's own short header, a tool server's name, or a workflow's name.
   */
  header?: string;
  /**
   * The question.
   */
  text: string;
  /**
   * The kind of answer the question takes.
   */
  kind: QuestionKind;
  /**
   * The summary line, where the agent sent one.
   */
  heading?: string;
  /**
   * The question's own helper line, drawn faint under its text.
   */
  description?: string;
  /**
   * The option rows; empty on a secret question.
   */
  options: QuestionOption[];
  /**
   * The provider's own reading of whether several picks go back together.
   */
  severalAnswers: boolean;
  /**
   * Whether the answer is masked and never stored.
   */
  secret: boolean;
  /**
   * Whether the answer is a folder picked with the platform's own chooser, never typed: a
   * workflow form's `path` field sets it, and such a question takes only a path or a skip;
   * absent reads false.
   */
  path?: boolean;
  /**
   * Whether the form must have this field answered. A tool server's form field and a workflow
   * wait's question set it; a producer that sets it on a question with options makes that
   * question refuse typed text, and a question with it true takes no skip.
   */
  required?: boolean;
  /**
   * The answer the field starts from, present only where the form declared one.
   */
  default?: QuestionDefault;
  /**
   * The smallest number a numeric field takes, where the form bounds it.
   */
  minimum?: number;
  /**
   * The largest number a numeric field takes, where the form bounds it.
   */
  maximum?: number;
  /**
   * How far the arrow keys move a number field, where the question sets it.
   */
  step?: number;
  /**
   * A short unit drawn as a suffix inside a number field, where the question sets one.
   */
  unit?: string;
  /**
   * A text field's faint hint while it is empty, where the question sets one.
   */
  placeholder?: string;
}
/**
 * `question.opened`: a question waiting for its run became answerable once the run read running,
 * in the write that moves the run to `waitingForInput` on it, so its card is no longer greyed.
 */
export interface QuestionOpenedPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The question.
   */
  questionId: QuestionId;
}
/**
 * `question.canceled`: an open question, or one waiting for its run, ended unanswered, by its
 * turn, its provider or its run, or by the person closing a tool server's form, so its card stays
 * closed after a reload and on every device, and no `user.message.sent` is written.
 */
export interface QuestionCanceledPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The question.
   */
  questionId: QuestionId;
  /**
   * Why it ended.
   */
  reason: QuestionCanceledReason;
  /**
   * The device that closed the tool server's form; absent where its turn, its provider or its
   * run ended it.
   */
  deviceId?: DeviceId;
}
/**
 * `question.wait.settled`: the write that ended a workflow form or reply wait settled the
 * question its wait holds, so its card closes on every open copy and stays closed after a reload.
 */
export interface QuestionWaitSettledPayload {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The workflow wait whose question is settled.
   */
  waitId: string;
  /**
   * How the wait ended.
   */
  outcome: QuestionWaitOutcome;
  /**
   * The device whose answer settled the wait. A timeout or a stopped run has no answerer.
   */
  deviceId?: DeviceId;
}
/**
 * The `question.resolve` result: the record's settled state, or the kept reply.
 */
export interface QuestionResolveResponse {
  /**
   * The question.
   */
  questionId: QuestionId;
  /**
   * The record's settled state, or `kept` for a reply kept for the tool server's next ask.
   */
  state: QuestionResolveState;
}
/**
 * One composer card visible before a gap in the session stream.
 */
export interface AnswerCard {
  /**
   * The kind of ask.
   */
  kind: AnswerCardKind;
  /**
   * The approval request, question, workflow wait or plan id.
   */
  id: string;
}
/**
 * The device that settled a displayed card, read from the session log without the answer text.
 */
export interface CardAnswer {
  /**
   * The displayed card.
   */
  card: AnswerCard;
  /**
   * The device that answered.
   */
  deviceId: DeviceId;
  /**
   * Which approval press was accepted, where recorded.
   */
  clientResolutionId?: string;
}
/**
 * The session whose questions are shown above its message box.
 */
export interface QuestionListRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * Cards visible here when the stream lost events. Omitted on ordinary list reads.
   *
   * @minItems 1
   * @maxItems 128
   */
  displayed?: [AnswerCard, ...AnswerCard[]];
}
/**
 * The session's active asks in arrival order. Each run question carries its current state.
 */
export interface QuestionListResponse {
  /**
   * The pages of each ask, whether the agent waits or keeps working.
   */
  questions: QuestionAskedPayload[];
  /**
   * A workflow answer still visible in the place of its question.
   */
  receipt?: QuestionReceipt;
  /**
   * Committed device answers to the displayed cards, in log order.
   */
  answers?: CardAnswer[];
}

export {
  validateQuestionAskedPayload,
  validateQuestionAskedState,
  validateQuestionCanceledPayload,
  validateQuestionCanceledReason,
  validateQuestionDefault,
  validateQuestionId,
  validateQuestionKind,
  validateQuestionOpenedPayload,
  validateQuestionOption,
  validateQuestionPrompt,
  validateQuestionWaitOutcome,
  validateQuestionWaitSettledPayload,
} from "./checks/question.js";

/** The methods of {@link QUESTION_METHOD_DESCRIPTORS}, each with its kind. */
export interface QuestionMethodDescriptors {
  readonly "question.list": {
    readonly method: "question.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "question.resolve": {
    readonly method: "question.resolve";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link QUESTION_METHOD_DESCRIPTORS}. */
export interface QuestionMethodTypes {
  readonly "question.list": {
    readonly params: QuestionListRequest;
    readonly result: QuestionListResponse;
  };
  readonly "question.resolve": {
    readonly params: QuestionResolveRequest;
    readonly result: QuestionResolveResponse;
  };
}
/** The `question.*` methods a client calls. */
export const QUESTION_METHOD_DESCRIPTORS: QuestionMethodDescriptors = /* @__PURE__ */ Object.freeze(
  {
    "question.list": /* @__PURE__ */ Object.freeze({
      method: "question.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
    "question.resolve": /* @__PURE__ */ Object.freeze({
      method: "question.resolve",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
  },
);
