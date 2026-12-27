import type { ReactNode } from "react";
import {
  DEFAULT_WORKFLOW_CHAIN_ASK_AFTER_RUNS,
  RUN_TIME_LIMIT_MINUTES,
  WORKFLOW_CHAIN_ASK_AFTER_RUNS_STEPS,
} from "@ai-sidekicks/contracts/daemon/config";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { PreferenceChoiceRow } from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useRuntimeSetting, type RuntimeConfig } from "./hooks/useRuntimeResource.js";
import { RUNTIME_CONTROLS } from "./controls.js";
import { LimitField } from "#renderer/features/settings/components/LimitField.js";

const NO_TIME_LIMIT = { value: "", label: "No limit" };
const TIME_LIMITS = [
  NO_TIME_LIMIT,
  ...RUN_TIME_LIMIT_MINUTES.map((minutes) => ({
    value: String(minutes),
    label:
      minutes < 60
        ? formatCount(minutes) + " minutes"
        : minutes === 60
          ? "1 hour"
          : formatCount(minutes / 60) + " hours",
  })),
];
const CHAIN_LIMITS = [
  ...WORKFLOW_CHAIN_ASK_AFTER_RUNS_STEPS.map(chainOption),
  { value: "", label: "Never ask" },
];

/** The workflow guards, session defaults and diagnostic recording switches for this computer. */
export function RuntimeLimits({ config }: { readonly config: RuntimeConfig }): ReactNode {
  const { value, pending, refusal, refresh } = config;
  const chain = useRuntimeSetting(config, "workflowChainAskAfterRuns");
  const time = useRuntimeSetting(config, "runTimeLimitMinutes");
  const steps = useRuntimeSetting(config, "maxStepsPerTurn");
  const spend = useRuntimeSetting(config, "spendLimitUsdMicros");
  const tokens = useRuntimeSetting(config, "tokensPerRun");
  const memory = useRuntimeSetting(config, "toolMemoryCapBytes");
  const traces = useRuntimeSetting(config, "recordTraces");
  const messages = useRuntimeSetting(config, "recordProviderMessages");
  const disabled = pending !== undefined;
  return (
    <section className="meridian-settings-page__block">
      {value && (
        <>
          <PreferenceChoiceRow
            control={RUNTIME_CONTROLS.chainLimit}
            tooltip="When runs that start other runs — Execute workflow, error and session-event triggers — have started this many from one start, the next one waits for you."
            value={String(value.workflowChainAskAfterRuns ?? "")}
            options={CHAIN_LIMITS}
            defaultOption={chainOption(DEFAULT_WORKFLOW_CHAIN_ASK_AFTER_RUNS)}
            isPending={disabled}
            onChoose={(choice) => {
              void chain.save({
                workflowChainAskAfterRuns:
                  WORKFLOW_CHAIN_ASK_AFTER_RUNS_STEPS.find((runs) => String(runs) === choice) ??
                  null,
              });
            }}
          />
          {chain.refusal && <InlineRefusal {...chain.refusal} />}
          <PreferenceChoiceRow
            control={RUNTIME_CONTROLS.runTime}
            tooltip="Ends a run that has been working longer than this and marks it timed out. Time a run spends waiting on you does not count, and the workflow's schedule keeps firing."
            value={String(value.runTimeLimitMinutes ?? "")}
            options={TIME_LIMITS}
            defaultOption={NO_TIME_LIMIT}
            isPending={disabled}
            onChoose={(choice) => {
              void time.save({
                runTimeLimitMinutes:
                  RUN_TIME_LIMIT_MINUTES.find((minutes) => String(minutes) === choice) ?? null,
              });
            }}
          />
          {time.refusal && <InlineRefusal {...time.refusal} />}
          <LimitField
            control={RUNTIME_CONTROLS.steps}
            kind="steps"
            value={value.maxStepsPerTurn}
            hint="How many steps a sidekick may take in one turn before it stops and asks you to continue. Unlimited is what each provider does on its own. A session can set its own number in its inspector."
            disabled={disabled}
            discardRefusal={steps.discardRefusal}
            save={(maxStepsPerTurn) => steps.save({ maxStepsPerTurn })}
          />
          {steps.refusal && <InlineRefusal {...steps.refusal} />}
          <LimitField
            control={RUNTIME_CONTROLS.spend}
            kind="spend"
            value={value.spendLimitUsdMicros}
            hint="Dollars per new session across all its providers and accounts."
            disabled={disabled}
            discardRefusal={spend.discardRefusal}
            save={(spendLimitUsdMicros) => spend.save({ spendLimitUsdMicros })}
          />
          {spend.refusal && <InlineRefusal {...spend.refusal} />}
          <LimitField
            control={RUNTIME_CONTROLS.tokens}
            kind="tokens"
            value={value.tokensPerRun}
            hint="Input and output tokens together for one run in a new session."
            disabled={disabled}
            discardRefusal={tokens.discardRefusal}
            save={(tokensPerRun) => tokens.save({ tokensPerRun })}
          />
          {tokens.refusal && <InlineRefusal {...tokens.refusal} />}
          <LimitField
            control={RUNTIME_CONTROLS.memory}
            kind="size"
            value={value.toolMemoryCapBytes}
            hint={
              value.toolMemoryCapEnforceable
                ? "Applies to a command and its child processes. Enter bytes or a size such as 2 GiB."
                : "This computer cannot enforce a memory cap for tool processes."
            }
            disabled={disabled}
            discardRefusal={memory.discardRefusal}
            save={(toolMemoryCapBytes) => memory.save({ toolMemoryCapBytes })}
          />
          {memory.refusal && <InlineRefusal {...memory.refusal} />}
          <PreferenceToggleRow
            control={RUNTIME_CONTROLS.traces}
            checked={value.recordTraces}
            checkedByDefault={false}
            isPending={disabled}
            onCheckedChange={(recordTraces) => {
              void traces.save({ recordTraces });
            }}
          />
          {traces.refusal && <InlineRefusal {...traces.refusal} />}
          <PreferenceToggleRow
            control={RUNTIME_CONTROLS.providerMessages}
            checked={value.recordProviderMessages}
            descriptionLines={[value.providerMessagesPath]}
            checkedByDefault={false}
            isPending={disabled}
            onCheckedChange={(recordProviderMessages) => {
              void messages.save({ recordProviderMessages });
            }}
          />
          {messages.refusal && <InlineRefusal {...messages.refusal} />}
        </>
      )}
      {refusal && (
        <InlineRefusal
          isQuiet
          code={refusal.code}
          detail={refusedActWords("load settings", refusal)}
          attempt={refusal}
          onTryAgain={refresh}
        />
      )}
    </section>
  );
}

function chainOption(runs: number): { value: string; label: string } {
  return { value: String(runs), label: formatCount(runs) + " runs" };
}
