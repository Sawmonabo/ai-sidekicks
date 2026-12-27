import { AgentIdentity } from "#renderer/components/AgentIdentity/AgentIdentity.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { catalogOrigin } from "#renderer/store/catalog-origin.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";
import { isDeclaredUnavailable, type CommandListEntry } from "../entries.js";

/** A single option. Rows retain the input's caret even when picked with the mouse. */
export function CommandListRow(props: {
  readonly entry: CommandListEntry;
  readonly rowElementId: string;
  readonly isActive: boolean;
  readonly isPending: boolean;
  readonly onSelect: () => void;
  readonly onActivate: () => void;
}): React.JSX.Element {
  const { entry } = props;
  const unavailable = isDeclaredUnavailable(entry);
  const disabled = props.isPending || unavailable;
  const sections = useProviderSections();
  const origin =
    entry.source === "skill"
      ? catalogOrigin(entry.skill, sections)
      : entry.source === "provider"
        ? (entry.scope ?? providerNameOf(sections, entry.providerName))
        : undefined;
  const prefix = entry.source === "console" || entry.source === "provider" ? "/" : "";
  const name = (
    <span className="meridian-command-discovery__name" data-prefix={prefix}>
      <WireFigure value={entry.name} />
    </span>
  );
  return (
    <li
      className="meridian-command-discovery__row"
      id={props.rowElementId}
      role="option"
      aria-selected={props.isActive}
      aria-disabled={disabled || undefined}
      onMouseDown={(event) => event.preventDefault()}
      onMouseMove={disabled ? undefined : props.onSelect}
      onClick={disabled ? undefined : props.onActivate}
    >
      {entry.source === "agent" ? (
        <AgentIdentity
          definition={entry.agent}
          origin={[
            ...(entry.agent.originProvider === entry.form.targetProvider
              ? []
              : [providerNameOf(sections, entry.form.targetProvider)]),
            catalogOrigin(entry.agent, sections),
            ...(entry.agent.origin === "plugin" ? [entry.agent.scope] : []),
          ].join(" · ")}
        />
      ) : (
        <>
          {entry.source === "argument" && entry.path !== undefined ? (
            <HoverLabel
              text={entry.path}
              textRole={entry.path === entry.name ? "visible-text" : "description"}
            >
              {name}
            </HoverLabel>
          ) : (
            name
          )}
          {origin === undefined ? null : (
            <span className="meridian-command-discovery__origin">{origin}</span>
          )}
          {entry.source === "skill" && entry.hint !== undefined ? (
            <HoverLabel
              text={entry.skill.folderPath}
              textRole={entry.skill.folderPath === entry.hint ? "visible-text" : "description"}
            >
              <span className="meridian-command-discovery__hint">{entry.hint}</span>
            </HoverLabel>
          ) : null}
          {entry.source === "provider" && entry.hint ? (
            <span className="meridian-command-discovery__hint">{entry.hint}</span>
          ) : null}
          {!unavailable && entry.description !== undefined ? (
            <HoverLabel text={entry.description} textRole="visible-text">
              <span className="meridian-command-discovery__description">{entry.description}</span>
            </HoverLabel>
          ) : null}
        </>
      )}
      {unavailable ? (
        <span className="meridian-command-discovery__unavailable">
          {entry.loadError ?? "unavailable · the provider published this entry as disabled"}
        </span>
      ) : null}
    </li>
  );
}
