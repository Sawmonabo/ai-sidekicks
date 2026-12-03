import { expect, it, vi } from "vitest";

import type {
  ProviderImportId,
  SessionImportRequest,
  SessionImportStartResponse,
} from "@ai-sidekicks/contracts/provider/import";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { handAnsweredCall } from "#test/helpers/held-calls.js";
import { ProviderImportCall } from "./useProviderImportCall.js";

const REQUEST: SessionImportRequest = { provider: "claude" as ProviderId };

it("refuses a duplicate without disturbing the held import and takes the next press", async () => {
  const held = handAnsweredCall<SessionImportStartResponse>();
  const attempt = vi.fn(held.invoke);
  const start = new ProviderImportCall<SessionImportRequest, SessionImportStartResponse>(
    attempt,
    "import-start-failed",
  );
  const onChange = vi.fn();
  const unsubscribe = start.subscribe(onChange);
  expect(start.settlement()).toStrictEqual({ status: "unattempted" });

  const running = start.run(REQUEST);
  expect(start.settlement()).toStrictEqual({ status: "running", pressOrdinal: 1 });
  expect(await start.run(REQUEST)).toMatchObject({
    origin: "provider-import",
    code: "import-call-in-flight",
  });
  expect(attempt.mock.calls).toStrictEqual([[REQUEST]]);
  expect(start.settlement()).toStrictEqual({ status: "running", pressOrdinal: 1 });
  expect(onChange).toHaveBeenCalledTimes(1);

  const first = { importId: "provider-import-1" as ProviderImportId };
  held.open(first);
  expect(await running).toBeUndefined();
  expect(start.settlement()).toStrictEqual({ status: "settled", answer: first, pressOrdinal: 1 });

  const next = start.run(REQUEST);
  const second = { importId: "provider-import-2" as ProviderImportId };
  held.open(second);
  expect(await next).toBeUndefined();
  expect(attempt.mock.calls).toStrictEqual([[REQUEST], [REQUEST]]);
  expect(start.settlement()).toStrictEqual({ status: "settled", answer: second, pressOrdinal: 2 });
  unsubscribe();
});
