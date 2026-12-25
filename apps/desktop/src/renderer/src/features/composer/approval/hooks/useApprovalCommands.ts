// The approval card's rows, contributed to the command palette for as long as it is mounted.
//
// Which rows exist and what each sends are `contributions/commands.ts`'s; this
// hook registers them and keeps what they read current.

import { useState } from "react";

import { useRegisterCommands } from "#renderer/registries/commands/hooks/useRegisterCommands.js";
import { type CommandDefinition } from "#renderer/registries/commands/definition.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { APPROVAL_COMMAND_GROUP } from "#renderer/lib/approval-vocabulary.js";
import {
  APPROVAL_COMMAND_OWNER,
  approvalCommandId,
  approvalCommandRows,
  performApprovalCommand,
  type ApprovalCommandInput,
  type ApprovalCommandRow,
} from "../contributions/commands.js";

/** Contribute the card's acts for as long as it is mounted. */
export function useApprovalCommands(input: ApprovalCommandInput): void {
  const rows = approvalCommandRows(input);
  // Refreshed by every committed render, never in the render body: a discarded concurrent pass
  // would otherwise leave the on-screen row invoking what that pass saw.
  const inputRef = useLatestRef(input);

  // A palette already open keeps the exact command it offered. Withdrawing one request must
  // leave the other commands intact. A discarded render must not change their identity either.
  const [commands, setCommands] = useState<readonly CommandDefinition[]>([]);
  const kept = new Map(commands.map((command) => [command.id, command]));
  const next = rows.map((row) => {
    const id = approvalCommandId(row.record.id, row.kind);
    const current = kept.get(id);
    const target = input.draftFor?.(row.record.id);
    return current?.title === row.title &&
      current.feedback?.sessionId === input.sessionId &&
      current.target === target
      ? current
      : buildApprovalCommand(id, row, inputRef, input, target);
  });
  if (next.length !== commands.length || next.some((command, i) => command !== commands[i])) {
    setCommands(next);
  }

  useRegisterCommands(APPROVAL_COMMAND_OWNER, commands);
}

/** One command, reading everything that moves through the ref at invoke time. */
function buildApprovalCommand(
  id: string,
  row: ApprovalCommandRow,
  inputRef: React.RefObject<ApprovalCommandInput>,
  { sessionId, holdFailure }: ApprovalCommandInput,
  target: CommandDefinition["target"],
): CommandDefinition {
  const recordId = row.record.id;
  return {
    id,
    title: row.title,
    name: row.name,
    group: APPROVAL_COMMAND_GROUP,
    ...(target && { target }),
    feedback: {
      sessionId,
      ...(holdFailure && { holdFailure: (dismiss: () => void) => holdFailure(recordId, dismiss) }),
    },
    keywords: [row.record.category, row.record.requestedBy, "approval"],
    run: () => performApprovalCommand(row, inputRef.current),
  };
}
