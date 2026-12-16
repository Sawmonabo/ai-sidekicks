import {
  AGENT_ACCENT_HUES,
  type AgentDefinitionListEntry,
} from "@ai-sidekicks/contracts/agent/definition";
import { isGlyphName } from "#renderer/styles/glyphs.js";
import { formatHueWheelTokenName, tokenReference } from "#renderer/styles/tokens.js";
import { Glyph } from "../Glyph/Glyph.js";
import "./AgentIdentity.css";

/** An agent's outline glyph in its own color, with the session's allocated hue as fallback. */
export function AgentMark(props: {
  readonly definition: Pick<AgentDefinitionListEntry, "icon" | "accentHue"> | undefined;
  readonly fallbackHue?: string | undefined;
}): React.JSX.Element {
  const icon = props.definition?.icon;
  const hue = props.definition?.accentHue;
  const token =
    hue == null ? props.fallbackHue : formatHueWheelTokenName(AGENT_ACCENT_HUES.indexOf(hue));
  const style =
    token === undefined
      ? undefined
      : ({ "--meridian-glyph-color": tokenReference(token) } as React.CSSProperties);
  return (
    <span className="meridian-agent-mark" style={style}>
      <Glyph name={icon && isGlyphName(icon) ? icon : "agent"} />
    </span>
  );
}

/** The same name, role and origin in the library, command list and workflow chooser. */
export function AgentIdentity(props: {
  readonly definition: AgentDefinitionListEntry;
  readonly origin: string;
}): React.JSX.Element {
  const { definition } = props;
  return (
    <span className="meridian-agent-identity">
      <AgentMark definition={definition} />
      <span className="meridian-agent-identity__body">
        <strong>{definition.name}</strong>
        <span className="meridian-agent-identity__role">{definition.description}</span>
      </span>
      <span className="meridian-agent-identity__source">{props.origin}</span>
    </span>
  );
}
