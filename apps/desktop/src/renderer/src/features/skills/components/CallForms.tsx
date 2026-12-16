import type {
  SkillProviderAvailability,
  SkillProviderCallForm,
} from "@ai-sidekicks/contracts/skill";

import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";

/** What to type on each provider a saved or proposed folder reaches. */
export function CallForms({
  forms,
  availability,
}: {
  readonly forms: readonly SkillProviderCallForm[];
  readonly availability?: readonly SkillProviderAvailability[];
}): React.JSX.Element | null {
  const sections = useProviderSections();
  const visible = forms.filter(
    (form) =>
      availability === undefined ||
      availability.some((choice) => choice.provider === form.provider && choice.available),
  );
  if (visible.length === 0) return null;
  return (
    <span className="meridian-skills-inline">
      {visible.map(({ provider, callForm, hint }) => (
        <span key={provider}>
          {providerNameOf(sections, provider)} <code>{callForm}</code>
          {hint && <span className="meridian-skills-note"> · {hint}</span>}
        </span>
      ))}
    </span>
  );
}
