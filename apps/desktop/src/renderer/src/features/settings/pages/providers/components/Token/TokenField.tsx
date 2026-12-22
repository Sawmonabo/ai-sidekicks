import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { useId, type ReactNode, type Ref } from "react";

import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerSectionOf } from "#renderer/store/providers/name.js";
import { TOKEN_KEPT_WORDS, type SecretsPlace } from "../../secrets-place.js";

const TOKEN_PROMPT = "Paste the token you minted at the provider";

/** The same write-only field and driver-supplied cost notice for a new or replacement token. */
export function TokenField(props: {
  readonly provider: ProviderId;
  readonly inputRef: Ref<HTMLInputElement>;
  readonly secretsPlace: SecretsPlace | undefined;
}): ReactNode {
  const fieldId = useId();
  const { tokenLimitsLine } = providerSectionOf(useProviderSections(), props.provider);
  const storageLine = props.secretsPlace && TOKEN_KEPT_WORDS[props.secretsPlace].underField;
  return (
    <>
      <label htmlFor={fieldId} className="meridian-visually-hidden">
        {TOKEN_PROMPT}
      </label>
      <input
        className="meridian-form__input"
        id={fieldId}
        ref={props.inputRef}
        type="password"
        placeholder={TOKEN_PROMPT}
        size={TOKEN_PROMPT.length}
        autoComplete="off"
        spellCheck={false}
        required
      />
      {tokenLimitsLine === undefined ? null : (
        <p className="meridian-settings-page__aside">{tokenLimitsLine}</p>
      )}
      {storageLine && <p className="meridian-settings-page__aside">{storageLine}</p>}
    </>
  );
}
