import { useState } from "react";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { listedAccount } from "#renderer/lib/provider-accounts/listing.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { useComposerDraftText } from "../../hooks/useComposerDraftText.js";
import { readSlashCommandName } from "../../slash-command-syntax.js";

/** Follow the same registry as Settings for as long as this line is choosing an account. */
export function AccountCommand(
  props: Pick<ComposerProps, "bridge" | "frameStore" | "draftStore"> & {
    readonly draftKey: string;
    readonly provider: ProviderId | undefined;
  },
): React.JSX.Element | null {
  const { bridge, provider } = props;
  const { text } = useComposerDraftText(props.draftStore, props.draftKey);
  const wanted = readSlashCommandName(text) === "account" ? provider : undefined;
  const clock = useClock();
  const sections = useProviderSections();
  const [failure, setFailure] = useState<Refusal>();
  const { state } = useWindowTriggeredRead(bridge.transportReconnect, bridge, wanted, () =>
    wanted === undefined ? undefined : createProviderAccountRead(bridge, clock),
  );
  const section = provider === undefined ? undefined : providerSectionOf(sections, provider);
  const accounts =
    state.kind === "loaded" && section !== undefined
      ? state.value.accounts.flatMap((account) =>
          account.provider === provider ? (listedAccount(account, section) ?? []) : [],
        )
      : [];
  useBindComposerControls({
    account: {
      empty:
        state.kind === "not-loaded"
          ? "Reading accounts…"
          : state.kind === "failed"
            ? "Couldn’t read accounts"
            : "No accounts",
      press: (argument) => {
        if (argument !== "") return false;
        props.frameStore.navigate({ kind: "settings", page: "providers" });
        return true;
      },
      choices: () =>
        accounts.map(({ accountId, label }) => ({
          name: label,
          choose: () => {
            setFailure(undefined);
            void callDaemon(bridge, "provider.account.current.update", { accountId }).then(
              (reply) => {
                if (reply.status === "refused") setFailure(reply.refusal);
              },
            );
          },
        })),
    },
  });
  const problem = state.kind === "failed" ? state.refusal : failure;
  return problem === undefined ? null : <InlineRefusal {...problem} />;
}
