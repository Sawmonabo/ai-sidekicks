import { useState } from "react";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import type { DraftEntry } from "#renderer/store/drafts.js";
import { listedAccounts } from "#renderer/store/provider-accounts/fold.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { useComposerDraft } from "../../hooks/useComposerDraft.js";
import { readSlashCommandName } from "../../slash-command-syntax.js";

/** Follow the same registry as Settings for as long as this line is choosing an account. */
export function AccountCommand(
  props: Pick<ComposerProps, "bridge" | "frameStore" | "draftStore"> & {
    readonly draftKey: string;
    readonly section: ProviderSection | undefined;
  },
): React.JSX.Element | null {
  const { bridge, section, draftKey, draftStore } = props;
  const wanted = useComposerDraft(
    draftStore,
    draftKey,
    (entry) => section !== undefined && readSlashCommandName(entry?.text ?? "") === "account",
  );
  const clock = useClock();
  const [failure, setFailure] = useState<{
    readonly line: DraftEntry;
    readonly refusal: Refusal;
  }>();
  const showFailure = useComposerDraft(
    draftStore,
    draftKey,
    (entry) => failure !== undefined && entry === failure.line,
  );
  const { read, state, failure: readFailure } = useProviderAccountRead(bridge, clock, wanted);
  const accounts =
    state.kind === "loaded" && section !== undefined
      ? listedAccounts(state.value.accounts, [section])
      : [];
  useBindComposerControls({
    account: {
      empty:
        state.kind === "not-loaded"
          ? "Reading accounts…"
          : state.kind === "failed"
            ? ACCOUNT_LIST_READ_WORDS.refused
            : "No accounts",
      press: (argument) => {
        if (argument !== "") return false;
        props.frameStore.navigate({ kind: "settings", page: "providers" });
        return true;
      },
      choices: () =>
        accounts.map(({ accountId, label }) => ({
          name: label,
          choose: async () => {
            const line = draftStore.read(draftKey);
            setFailure(undefined);
            const reply = await read?.setCurrent(accountId);
            if (reply?.status === "refused" && line && draftStore.read(draftKey) === line)
              setFailure({ line, refusal: reply.refusal });
            return reply?.status === "served";
          },
        })),
    },
  });
  const problem = readFailure ?? (showFailure ? failure?.refusal : undefined);
  return problem === undefined ? null : <InlineRefusal {...problem} />;
}
