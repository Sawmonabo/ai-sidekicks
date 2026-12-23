import type { PluginReadResponse, PluginRef } from "@ai-sidekicks/contracts/plugin";

import { structuralKey } from "#renderer/lib/structural-key.js";
import { AppLinks } from "./AppLinks.js";

/** List every carried item. The provider describes a hook by the event a person recognizes. */
export function PluginDetails({
  plugin,
  details,
}: {
  readonly plugin: PluginRef;
  readonly details: PluginReadResponse;
}): React.JSX.Element {
  const { items, source, hasApps } = details;
  const groups = [
    { label: "Sidekick", rows: items.agents },
    { label: "Skill", rows: items.skills },
    { label: "Tool server", rows: items.mcpServers },
    { label: "Hook", rows: items.hooks },
  ];
  return (
    <div className="meridian-plugins__panel">
      <dl className="meridian-plugins__items">
        {groups.map(({ label, rows }) =>
          rows.map(({ name, description }, index) => (
            <div key={structuralKey([label, name, String(index)])}>
              <dt>{label}</dt>
              <dd>
                <strong>{name}</strong>
                {description && <span>{description}</span>}
              </dd>
            </div>
          )),
        )}
      </dl>
      {hasApps && <AppLinks plugin={plugin} />}
      <div className="meridian-plugins__note">
        From <code>{source.marketplace}</code>
        {source.repository && (
          <>
            {" "}
            · <code>{source.repository}</code> · <code>{source.commit}</code>
          </>
        )}
      </div>
    </div>
  );
}
