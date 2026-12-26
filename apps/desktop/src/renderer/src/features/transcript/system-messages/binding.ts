import {
  AGENT_PROVIDER_BINDING_CHANGED_EVENT,
  AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT,
  type AgentProviderBindingChangedPayload,
  type AgentProviderBindingChangeFailedPayload,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import {
  ACCOUNT_SWITCH_LABEL,
  DEFAULT_CONTEXT_LABEL,
  EFFORT_CHANGED_LABEL,
  MODEL_OPTIONS_CHANGED_LABEL,
  OUTPUT_SPEED_CHANGED_LABEL,
  SWITCH_BRIEF_LABEL,
  SWITCH_FAILED_LABEL,
  SWITCH_FAILURE_WORDS,
  SWITCH_LOSS_LABEL,
  SWITCH_LOSS_WORDS,
  SWITCH_LOSSES_LABEL,
  SWITCH_OTHER_ACCOUNT_LABEL,
  SWITCH_TO_LABEL,
  SWITCHED_TO_LABEL,
} from "@ai-sidekicks/contracts/transcript/search";

import { payerWords, readPayer } from "#renderer/lib/provider-accounts/listing.js";
import { effortWord } from "#renderer/lib/provider-binding/effort.js";
import { formatCount, formatDateTime } from "#renderer/lib/wire/figures.js";
import { historicalProviderName } from "#renderer/store/providers/name.js";
import {
  payloadOf,
  type ProjectedSessionEvent,
  type ProjectedTranscriptRow,
} from "#renderer/store/session/entities/vocabulary.js";
import type { SystemMessageContent } from "./content.js";

/** The conversation and display names used to describe a binding change. */
export interface BindingMessageContext {
  readonly agentId: string | undefined;
  readonly providers: readonly ProviderSection[];
  readonly accounts?: readonly ProviderAccount[] | undefined;
  readonly locale?: string;
}

const LOSSES = new Map<string, string>(SWITCH_LOSS_WORDS);
const FAILURES = new Map<string, string>(SWITCH_FAILURE_WORDS);

/** Read the registry only for a transcript with an account to name. */
export function namesSwitchedAccount(event: ProjectedSessionEvent): boolean {
  const changed = payloadOf(event, AGENT_PROVIDER_BINDING_CHANGED_EVENT);
  if (changed !== undefined) {
    return (
      changed.source === "currentAccount" ||
      (changed.from.providerName === changed.to.providerName &&
        changed.from.providerAccountId !== changed.to.providerAccountId)
    );
  }
  return (
    payloadOf(event, AGENT_PROVIDER_BINDING_CHANGE_FAILED_EVENT)?.attempted.providerAccountId !==
    undefined
  );
}

/** A settled change names its destination. A rerouted turn already has its own notice. */
export function bindingChanged(
  row: ProjectedTranscriptRow,
  context: BindingMessageContext,
): SystemMessageContent | undefined {
  const change = row.payload as unknown as AgentProviderBindingChangedPayload;
  if (
    change.source === "modelReroute" ||
    (context.agentId !== undefined && change.agentId !== context.agentId)
  )
    return undefined;
  const { from, to, declaredLosses } = change;
  if (change.continuity === "brief") {
    const provider = historicalProviderName(context.providers, to.providerName);
    const count = formatCount(declaredLosses.length, context.locale);
    const words = declaredLosses.length === 1 ? SWITCH_LOSS_LABEL : SWITCH_LOSSES_LABEL;
    return {
      label: `${SWITCHED_TO_LABEL} ${provider} · ${SWITCH_BRIEF_LABEL} · ${count} ${words}`,
      summary: declaredLosses.map((loss) => `• ${LOSSES.get(loss)!}`).join("\n"),
      ...(change.handOverBriefBytes === undefined
        ? {}
        : { briefBy: historicalProviderName(context.providers, from.providerName) }),
    };
  }
  if (from.providerName !== to.providerName) {
    const provider = historicalProviderName(context.providers, to.providerName);
    return { label: `${SWITCHED_TO_LABEL} ${provider}` };
  }
  if (change.source === "currentAccount" || from.providerAccountId !== to.providerAccountId) {
    const isCurrentAccount = change.source === "currentAccount";
    const previous = change.previousLandedProviderAccountId ?? from.providerAccountId;
    const name = accountName(context, change.landedProviderAccountId);
    const target = name ?? SWITCH_OTHER_ACCOUNT_LABEL;
    const when =
      context.locale === undefined ? undefined : formatDateTime(row.timestamp, context.locale);
    return {
      label: isCurrentAccount
        ? `${ACCOUNT_SWITCH_LABEL} ${target}`
        : `${SWITCHED_TO_LABEL} ${accountTarget(name)}`,
      summary: [
        previous === null
          ? undefined
          : `From ${accountName(context, previous) ?? SWITCH_OTHER_ACCOUNT_LABEL}`,
        `To ${target}`,
        when,
      ]
        .filter((line) => line !== undefined)
        .join("\n"),
    };
  }
  if (from.modelId !== to.modelId || from.largerWindow !== to.largerWindow) {
    const windowLabel =
      to.largerWindow !== undefined || from.largerWindow !== to.largerWindow
        ? ` · ${contextWindow(to.largerWindow, context.locale)}`
        : "";
    return { label: `${SWITCHED_TO_LABEL} ${to.modelId}${windowLabel}` };
  }
  if (from.effort !== to.effort) {
    return { label: `${EFFORT_CHANGED_LABEL} · ${effortWord(to.effort ?? "default")}` };
  }
  if (from.outputSpeed !== to.outputSpeed) {
    return { label: `${OUTPUT_SPEED_CHANGED_LABEL} · ${to.outputSpeed ?? "default"}` };
  }
  // Pinning the preview can settle a selection without changing any visible setting.
  if (
    from.options?.length !== to.options?.length ||
    from.options?.some(({ id, value }, index) => {
      const option = to.options?.[index];
      return option?.id !== id || option.value !== value;
    })
  ) {
    return { label: MODEL_OPTIONS_CHANGED_LABEL };
  }
  return undefined;
}

/** Only the switch's declared reason is shown. An expired login can reopen its own account. */
export function bindingChangeFailed(
  row: ProjectedTranscriptRow,
  context: BindingMessageContext,
): SystemMessageContent | undefined {
  const failed = row.payload as unknown as AgentProviderBindingChangeFailedPayload;
  if (context.agentId !== undefined && failed.agentId !== context.agentId) return undefined;
  const target = attemptedTarget(failed, context);
  const reason = FAILURES.get(failed.accountState ?? failed.reason)!;
  const accountId = failed.attempted.providerAccountId;
  return {
    label: `${SWITCH_TO_LABEL} ${target} ${SWITCH_FAILED_LABEL} · ${reason}`,
    ...(failed.accountState === "reauthRequired" &&
    accountId !== undefined &&
    context.accounts?.some((account) => account.accountId === accountId)
      ? { signInAccount: accountId }
      : {}),
  };
}

function attemptedTarget(
  { attempted, from }: AgentProviderBindingChangeFailedPayload,
  context: BindingMessageContext,
): string {
  if (attempted.providerName !== undefined && attempted.providerName !== from.providerName) {
    return historicalProviderName(context.providers, attempted.providerName);
  }
  if (attempted.modelId !== undefined) return attempted.modelId;
  if (attempted.largerWindow !== undefined)
    return contextWindow(attempted.largerWindow, context.locale);
  if (attempted.effort !== undefined) return `${effortWord(attempted.effort)} effort`;
  if (attempted.outputSpeed !== undefined) return `${attempted.outputSpeed} output speed`;
  if (attempted.options !== undefined) return "new model options";
  if (attempted.providerAccountId !== undefined) {
    return accountTarget(accountName(context, attempted.providerAccountId));
  }
  return historicalProviderName(context.providers, attempted.providerName ?? from.providerName);
}

function contextWindow(value: number | null | undefined, locale: string | undefined): string {
  return value === undefined || value === null
    ? DEFAULT_CONTEXT_LABEL
    : `${formatCount(value, locale)} context`;
}

function accountName(context: BindingMessageContext, id: string): string | undefined {
  return payerWords(readPayer(context.accounts, context.providers, id));
}

function accountTarget(name: string | undefined): string {
  return name === undefined ? SWITCH_OTHER_ACCOUNT_LABEL : `account ${name}`;
}
