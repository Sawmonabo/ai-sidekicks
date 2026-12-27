import { useCallback, useEffect, useRef, useState } from "react";

import type {
  WorkflowHumanFormPathAnswer,
  WorkflowHumanFormReadResponse,
} from "@ai-sidekicks/contracts/workflow/run/step/methods";
import type {
  WorkflowStepKey,
  WorkflowStepResolution,
} from "@ai-sidekicks/contracts/workflow/run/step/record";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import type { FolderSelection } from "#renderer/services/daemon/folder.js";
import { lastPathSegment } from "#renderer/lib/path-segment.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useSubmitAnswer } from "#renderer/features/workflows/hooks/useWorkflowAnswer.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { WorkflowCallState } from "#renderer/features/workflows/hooks/useWorkflowCall.js";
import {
  checkParamAnswers,
  hasConditionalParam,
  draftParamAnswers,
  seedParamAnswers,
  type ParamAnswers,
  type ParamIssues,
} from "#renderer/features/workflows/param-form/answers.js";
import { useWorkflowChecks } from "#renderer/features/workflows/param-form/hooks/useWorkflowChecks.js";

/** Where the step's form read stands. */
export type StepFormRead =
  | { readonly kind: "reading" }
  | {
      readonly kind: "read";
      readonly form: WorkflowHumanFormReadResponse;
      readonly answers: ParamAnswers;
    }
  | { readonly kind: "failed"; readonly refusal: ExtendedRefusal };

/** Everything a step's form panel draws, and the acts it takes. */
export interface StepFormHold {
  readonly read: StepFormRead;
  readonly notice: string | undefined;
  readonly answers: ParamAnswers;
  readonly issues: ParamIssues;
  readonly changeAnswers: (next: ParamAnswers) => void;
  readonly submit: () => void;
  readonly submitState: WorkflowCallState<unknown>;
  /** A draft the daemon refused to save, said in place; typing goes on. */
  readonly draftRefusal: Refusal | undefined;
  readonly readAgain: () => void;
}

/** Answers a person typed, and the read of the form they were typed against. */
interface TypedAnswers {
  readonly form: WorkflowHumanFormReadResponse;
  readonly answers: ParamAnswers;
}

/** How long typing rests before what was typed is saved to the daemon, in milliseconds. */
export const DRAFT_SAVE_REST_MS = 600;

/**
 * A step waiting on a form: the daemon's form read, the answers as they are typed, each saved to
 * the daemon once typing rests so a half-filled form survives a reload and nothing is kept in the
 * window, and the submit that replaces the form with its receipt. Saves go one at a time, each on
 * the revision the one before it returned; a save still resting when the form goes is sent then;
 * a secret's answer is never saved. A picked folder or file is sent in `paths` at its dotted place,
 * never in `fields`. An answer the form refuses is said in place and sends nothing. A press made
 * while the workflow checks load is held and sent once they answer, or dropped when they fail.
 */
export function useStepForm(
  bridge: PlatformBridge,
  stepKey: WorkflowStepKey,
  onAnswered: (answer: WorkflowStepResolution) => void,
): StepFormHold {
  const clock = useClock();
  const subject =
    `${stepKey.workflowRunId}/${stepKey.nodeId}/` +
    `${String(stepKey.attempt)}/${String(stepKey.executionIndex)}`;
  const [readRevision, setReadRevision] = useState(0);
  const { value: read } = useSubjectRead<StepFormRead, StepFormRead>(
    bridge,
    subject,
    async (_subject, signal) => {
      const reply = await callDaemon(bridge, "workflow.humanForm.read", stepKey, { signal });
      if (reply.status === "refused") {
        return { kind: "failed", refusal: reply.refusal };
      }
      const form = reply.value;
      const folders = new Map<string, FolderSelection>();
      for (const { field, path } of form.draft?.paths ?? []) {
        if (bridge.remote) {
          folders.set(field, { path, name: lastPathSegment(path) || path });
          continue;
        }
        const ref = reply.fileRefs?.[path];
        if (ref === undefined) {
          return {
            kind: "failed",
            refusal: refuse("workflows", "folder-unavailable", "The saved folder is unavailable"),
          };
        }
        folders.set(field, { ref, name: lastPathSegment(path) || path });
      }
      return {
        kind: "read",
        form,
        answers: seedParamAnswers(form.fields, form.draft?.formState, folders),
      };
    },
    { unsettled: () => ({ kind: "reading" }), settled: (value) => value },
    readRevision,
  );
  // The answers typed against one read of the form. Until the first change they are the read's
  // own seed: the saved draft where there is one, else each field's default.
  const [typed, setTyped] = useState<TypedAnswers | undefined>(undefined);
  const [issues, setIssues] = useState<ParamIssues>({});
  const [draftRefusal, setDraftRefusal] = useState<Refusal | undefined>(undefined);
  const draftRevision = useRef<number | undefined>(undefined);
  // The save resting until typing stops, and the draft it will send.
  const pendingSave = useRef<
    { handle: ScheduledHandle; draft: ReturnType<typeof draftParamAnswers> } | undefined
  >(undefined);
  // Whether a save is in flight, and the newest draft waiting behind it.
  const isSaving = useRef(false);
  const queuedDraft = useRef<ReturnType<typeof draftParamAnswers> | undefined>(undefined);
  const form = read.kind === "read" ? read.form : undefined;
  const answers: ParamAnswers =
    read.kind !== "read" ? {} : typed?.form === read.form ? typed.answers : read.answers;

  const saveDraft = useCallback(
    function sendDraft(draft: ReturnType<typeof draftParamAnswers>): void {
      if (isSaving.current) {
        queuedDraft.current = draft;
        return;
      }
      isSaving.current = true;
      const expectedRevision = draftRevision.current;
      void callDaemon(bridge, "workflow.humanForm.draft.update", {
        ...stepKey,
        ...draft,
        ...(expectedRevision === undefined ? {} : { expectedRevision }),
      }).then((reply) => {
        isSaving.current = false;
        if (reply.status === "refused") {
          setDraftRefusal(reply.refusal);
        } else {
          draftRevision.current = reply.value.revision;
          setDraftRefusal(undefined);
        }
        const next = queuedDraft.current;
        queuedDraft.current = undefined;
        if (next !== undefined) {
          sendDraft(next);
        }
      });
    },
    [bridge, stepKey],
  );

  // A save still resting when the form goes is sent at once, so the last typing is not lost.
  const latestSaveDraft = useLatestRef(saveDraft);
  useEffect(
    () => () => {
      const resting = pendingSave.current;
      if (resting !== undefined) {
        pendingSave.current = undefined;
        clock.cancel(resting.handle);
        latestSaveDraft.current(resting.draft);
      }
    },
    [clock, latestSaveDraft],
  );

  const changeAnswers = useCallback(
    (next: ParamAnswers) => {
      if (form === undefined) {
        return;
      }
      if (typed?.form !== form) {
        draftRevision.current = form.draft?.revision;
      }
      setTyped({ form, answers: next });
      if (pendingSave.current !== undefined) {
        clock.cancel(pendingSave.current.handle);
      }
      const draft = draftParamAnswers(form.fields, next);
      pendingSave.current = {
        draft,
        handle: clock.scheduleTimeout(() => {
          pendingSave.current = undefined;
          saveDraft(draft);
        }, DRAFT_SAVE_REST_MS),
      };
    },
    [clock, form, saveDraft, typed],
  );

  const submission = useSubmitAnswer(
    (request: {
      readonly fields: Record<string, unknown>;
      readonly paths: WorkflowHumanFormPathAnswer[];
      readonly expectedRevision: number;
    }) => {
      // Hold the last unsaved edit through submission. If the service refuses, the ordinary
      // draft queue still saves it, including when the panel closed while the call was in flight.
      const pending = pendingSave.current;
      const unsaved = pending?.draft ?? queuedDraft.current;
      if (pending !== undefined) clock.cancel(pending.handle);
      pendingSave.current = undefined;
      queuedDraft.current = undefined;
      return callDaemon(bridge, "workflow.humanForm.submit", { ...stepKey, ...request }).then(
        (reply) => {
          if (reply.status === "refused" && unsaved !== undefined) saveDraft(unsaved);
          return reply;
        },
      );
    },
    (submitted) => {
      onAnswered({ kind: "answered", at: submitted.submittedAt });
    },
  );

  // The form asks for the checks wherever a field waits on them; this hook only follows them.
  const checks = useWorkflowChecks(false);
  const [held, hold] = useState<symbol>();
  const sendAnswers = useCallback(() => {
    if (form === undefined) {
      return;
    }
    const check = checkParamAnswers(form.fields, answers);
    if (check.kind === "invalid") {
      setIssues(check.issues);
      return;
    }
    setIssues({});
    submission.take({
      fields: check.values,
      paths: check.paths,
      expectedRevision: form.formRevision,
    });
  }, [answers, form, submission]);
  const submit = useCallback(() => {
    if (form === undefined) {
      return;
    }
    // A field the checks have not read yet cannot be told shown or hidden, so the press waits.
    if (hasConditionalParam(form.fields) && checks.state !== "ready") {
      hold(bridge.transportReconnect.connection);
      return;
    }
    sendAnswers();
  }, [bridge, checks.state, form, sendAnswers]);
  // The held press goes once the checks answer; the form's own failure line stands for one dropped.
  useEffect(() => {
    if (held === undefined) return;
    const active =
      (!bridge.remote || held === bridge.transportReconnect.connection) && !submission.notice;
    if (active && checks.state !== "ready" && checks.state !== "failed") return;
    hold(undefined);
    if (active && checks.state === "ready") {
      sendAnswers();
    }
  }, [bridge, checks.state, held, sendAnswers, submission.notice]);

  const readAgain = useCallback(() => {
    setReadRevision((revision) => revision + 1);
  }, []);

  return {
    read,
    answers,
    issues,
    changeAnswers,
    submit,
    submitState: submission.state,
    notice: submission.notice,
    draftRefusal,
    readAgain,
  };
}
