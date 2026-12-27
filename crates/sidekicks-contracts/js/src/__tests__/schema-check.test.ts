// The runtime pieces every generated check calls, the byte measure of a capped value and the format
// rules, and the generated checks themselves, run against the Rust checks' web-address and
// tagged-union case tables, parsed strictly with zod.
import { describe, expect, it } from "vitest";
import { z } from "zod";

import { readCaseTable } from "./case-table.test-support.js";
import { validateApprovalProjectionRow } from "../generated/approval.js";
import { validateArtifactReadRequest } from "../generated/artifacts/operations.js";
import { validateHostingAddress } from "../generated/git/shared.js";
import { validateMcpServerReadResponse } from "../generated/mcp/server.js";
import { validatePreviewPortTicketIssueResponse } from "../generated/preview/port.js";
import { validateQueueItemSummary } from "../generated/run/queue.js";
import {
  PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN,
  validateProviderAccountSignInResponse,
} from "../generated/provider/account/sign-in.js";
import { validateAgentRunInterveneRequest } from "../generated/run/intervention.js";
import { validateTerminalControlChangedPayload } from "../generated/terminal.js";
import { validateTranscriptBodyReadResponse } from "../generated/transcript/operations.js";
import { validateTranscriptRowContent } from "../generated/transcript/row.js";
import { WEB_ADDRESS_FAULTS } from "../generated/web-address.js";
import { validateWorkflowRunReadResponse } from "../generated/workflow/run/records.js";
import { validateWorkflowStep } from "../generated/workflow/run/step/record.js";
import { jsonUtf8ByteLength } from "../jsonrpc/byte-length.js";
import { SCHEMA_FORMATS, wireByteLength, type SchemaCheck } from "../schema-check.js";
import { webAddressFault } from "../web-address/rule.js";

describe("wireByteLength", () => {
  it("counts every attachment a nested placeholder names beside the JSON", () => {
    const value = { entries: [{ audio: { $bytes: 0 } }, { image: { $bytes: 1 } }] };
    expect(wireByteLength(value, [new Uint8Array(10), new Uint8Array(7)])).toBe(
      jsonUtf8ByteLength(value) + 17,
    );
  });

  it("measures infinite where a placeholder names no attachment", () => {
    expect(wireByteLength({ audio: { $bytes: 1 } }, [new Uint8Array(10)])).toBe(
      Number.POSITIVE_INFINITY,
    );
    expect(wireByteLength({ audio: { $bytes: 0 } }, undefined)).toBe(Number.POSITIVE_INFINITY);
  });
});

// The web-address case table the Rust checks read too, so the two sides cannot drift. Parsed, not
// cast, so a fault outside the closed set fails here as it fails the Rust suite.
const webAddressText = z
  .object({
    name: z.string(),
    text: z.string(),
    web: z.string().nullable(),
    https: z.string().nullable(),
  })
  .strict();

const webAddressCases = readCaseTable(
  z
    .object({
      faults: z.array(
        z.object({ address: z.string(), fault: z.enum(WEB_ADDRESS_FAULTS).nullable() }).strict(),
      ),
      texts: z.array(webAddressText),
      httpsCap: z.int().positive(),
      capped: z.array(webAddressText.omit({ web: true })),
    })
    .strict(),
  "web-address.json",
);

describe("SCHEMA_FORMATS", () => {
  it.each(webAddressCases.faults)(
    "judges $address as a web address exactly when it draws no fault",
    ({ address, fault }) => {
      expect(webAddressFault(new URL(address))).toBe(fault);
      expect(SCHEMA_FORMATS["web-url"](address)).toBe(fault === null);
    },
  );

  it("holds a number to its Rust integer type's range", () => {
    expect(SCHEMA_FORMATS.uint32.validate(0xffff_ffff)).toBe(true);
    expect(SCHEMA_FORMATS.uint32.validate(0x1_0000_0000)).toBe(false);
    expect(SCHEMA_FORMATS.uint32.validate(-1)).toBe(false);
    expect(SCHEMA_FORMATS.uint32.validate(1.5)).toBe(false);
    expect(SCHEMA_FORMATS.int64.validate(-(2 ** 63))).toBe(true);
    expect(SCHEMA_FORMATS.int64.validate(2 ** 64)).toBe(false);
    expect(SCHEMA_FORMATS.int64.validate(-(2 ** 64))).toBe(false);
  });
});

// Each generated check runs its address type's whole schema: the format, the patterns beside it
// (the `http` start of a web address, the NUL an https: address may not carry) and the cap.
describe("the generated web address checks", () => {
  it.each(webAddressCases.texts)(
    "take $name exactly where the Rust address types keep it",
    ({ text, web, https }) => {
      expect(validateHostingAddress(text)).toBe(web !== null);
      expect(validatePreviewPortTicketIssueResponse({ address: text })).toBe(https !== null);
    },
  );

  // The product's capped address takes 2048 code points, not the table's cap: leading spaces,
  // which both sides trim, fill the difference, so each row is measured as sent at the table's cap.
  it.each(webAddressCases.capped)(
    "caps $name as sent, exactly where the Rust address type does",
    ({ text, https }) => {
      const padding = " ".repeat(
        PROVIDER_SIGN_IN_VERIFICATION_URI_MAX_LEN - webAddressCases.httpsCap,
      );
      const response = {
        attemptId: "attempt",
        verificationUri: `${padding}${text}`,
        isBrowserOpenedByProvider: false,
      };
      expect(validateProviderAccountSignInResponse(response)).toBe(https !== null);
    },
  );
});

// The check of each type the tagged-union table names, one per shape a union takes: at a type's
// root, reached through a member, written in place in members, inside another union's arm, and
// beside a conditional, dependent-member or rule-list keyword.
const TAGGED_UNION_CHECKS: Readonly<Record<string, SchemaCheck<unknown>>> = {
  TranscriptRowContent: validateTranscriptRowContent,
  TranscriptBodyReadResponse: validateTranscriptBodyReadResponse,
  ArtifactReadRequest: validateArtifactReadRequest,
  McpServerReadResponse: validateMcpServerReadResponse,
  AgentRunInterveneRequest: validateAgentRunInterveneRequest,
  TerminalControlChangedPayload: validateTerminalControlChangedPayload,
  ApprovalProjectionRow: validateApprovalProjectionRow,
  WorkflowRunReadResponse: validateWorkflowRunReadResponse,
};

const taggedUnionCases = readCaseTable(
  z
    .object({
      cases: z.array(
        z
          .object({
            name: z.string(),
            type: z.enum(Object.keys(TAGGED_UNION_CHECKS) as [string, ...string[]]),
            value: z.unknown(),
          })
          .strict(),
      ),
    })
    .strict(),
  "tagged-unions.json",
);

describe("the generated checks of tagged unions", () => {
  it.each(taggedUnionCases.cases)("take $name, which the Rust type takes", ({ type, value }) => {
    const check = TAGGED_UNION_CHECKS[type]!;
    expect(check(value), JSON.stringify(check.errors)).toBe(true);
  });
});

// A union whose arms share a tag and differ by another, each arm closed: the check reads every
// arm's own tag before the closed object refuses a member, so a valid arm past the first is taken
// and a member no arm declares is still refused.
const WAITING_STEP = {
  status: "waiting",
  workflowVersionId: "019b7a40-0280-75e5-8510-ada11a5a7002",
  isActive: true,
  workflowRunId: "9b2f1c3e-4d5a-4b6c-8d7e-0f1a2b3c4d5e",
  nodeId: "review",
  attempt: 1,
  executionIndex: 0,
  source: [],
  startedAt: "2026-11-09T06:00:00.000Z",
  inputRef: { kind: "inline", items: [] },
  outputRef: { kind: "inline", items: [] },
  outputItemCounts: [],
  logRef: { kind: "inline", items: [] },
  totalMemoryWaitMs: 0,
};

const WAITING_STEPS: readonly (readonly [string, Readonly<Record<string, unknown>>])[] = [
  [
    "account",
    {
      waitCause: "account",
      waitAccount: {
        providerAccountId: "019b7a40-0280-75e5-8510-ada11a5a7201",
        provider: "claude",
        label: "Work",
      },
    },
  ],
  [
    "reply",
    {
      waitCause: "reply",
      question: {
        questionId: "019b7a40-0280-75e5-8510-ada11a5a7001",
        waitId: "019b7a40-0280-75e5-8510-ada11a5a7101",
        prompt: "Which label should these issues get?",
      },
    },
  ],
  [
    "approval",
    { waitCause: "approval", approvalPurpose: "publish", prompt: "Approve the release?" },
  ],
  ["form", { waitCause: "form", prompt: "Enter a version." }],
  ["chain", { waitCause: "chain" }],
];

const QUEUED_MESSAGE = {
  kind: "message",
  id: "019b7a40-0280-75e5-8510-ada11a5a7301",
  position: 0,
  content: "Rename the config loader",
  isSentNow: false,
  createdAt: "2026-11-09T06:00:00.000Z",
  updatedAt: "2026-11-09T06:01:00.000Z",
};

const QUEUE_ITEM_STATES: readonly (readonly [string, Readonly<Record<string, unknown>>])[] = [
  ["admitted", { state: "admitted" }],
  ["superseded", { state: "superseded" }],
  ["canceled", { state: "canceled" }],
  ["notDelivered", { state: "notDelivered", notDeliveredReason: { kind: "timedOut" } }],
];

const interrupt = taggedUnionCases.cases.find(
  (taggedCase) => taggedCase.type === "AgentRunInterveneRequest",
)?.value;

describe("the generated checks of a union whose arms share a tag", () => {
  it.each(WAITING_STEPS)("take a step waiting on its %s", (_cause, arm) => {
    const step = { ...WAITING_STEP, ...arm };
    expect(validateWorkflowStep(step), JSON.stringify(validateWorkflowStep.errors)).toBe(true);
    expect(validateWorkflowStep({ ...step, undeclared: true })).toBe(false);
  });

  it.each(QUEUE_ITEM_STATES)("take a queued message once it is %s", (_state, arm) => {
    const item = { ...QUEUED_MESSAGE, ...arm };
    expect(validateQueueItemSummary(item), JSON.stringify(validateQueueItemSummary.errors)).toBe(
      true,
    );
    expect(validateQueueItemSummary({ ...item, undeclared: true })).toBe(false);
  });

  it("refuses an interrupt carrying a member no arm declares", () => {
    expect(validateAgentRunInterveneRequest(interrupt)).toBe(true);
    expect(validateAgentRunInterveneRequest({ ...(interrupt as object), undeclared: true })).toBe(
      false,
    );
  });
});
