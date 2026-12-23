import { useState } from "react";
import { HOOK_EVENTS, hookEventWords } from "#renderer/lib/hook-events.js";
import type { AgentHooks } from "@ai-sidekicks/contracts/agent/definition";
import {
  groupHandlers,
  HANDLER_FORMS,
  handlerRows,
  isToolEvent,
  type HandlerRow,
} from "../handlers.js";

/** Edit one action inline. A tool handler retains its own server and input template. */
export function HandlerList(props: {
  readonly value: AgentHooks | null;
  readonly onChange: ((hooks: AgentHooks | null) => void) | undefined;
}): React.JSX.Element {
  const { onChange } = props;
  const rows = handlerRows(props.value);
  const [editing, setEditing] = useState<HandlerRow["handler"]>();
  return (
    <section className="meridian-agent-stack">
      <h2>Hooks</h2>
      {rows.length === 0 && onChange === undefined && <span>None</span>}
      {rows.map(({ event, matcher, handler }, index) => {
        const kind = handler["type"] as keyof typeof HANDLER_FORMS;
        const form = HANDLER_FORMS[kind];
        const when = hookEventWords(event);
        const value = form === undefined ? "Other action" : String(handler[form.field] ?? "");
        const summary = [
          when,
          matcher,
          form?.label,
          kind === "mcp_tool" ? String(handler["server"] ?? "") : undefined,
          value,
        ]
          .filter(Boolean)
          .join(" · ");
        function update(next: HandlerRow): void {
          setEditing(next.handler);
          onChange?.(groupHandlers(rows.with(index, next)));
        }
        function setField(key: string, text: string): void {
          update({ event, matcher, handler: { ...handler, [key]: text } });
        }
        return (
          <div key={index} className="meridian-agent-stack">
            {form === undefined || onChange === undefined || handler !== editing ? (
              <div className="meridian-agent-inline">
                <span>{summary}</span>
                {onChange !== undefined && form !== undefined && (
                  <button
                    type="button"
                    className="meridian-link-button"
                    onClick={() => setEditing(handler)}
                  >
                    Edit
                  </button>
                )}
                {onChange !== undefined && (
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    onClick={() => onChange(groupHandlers(rows.filter((_, at) => at !== index)))}
                  >
                    Remove
                  </button>
                )}
              </div>
            ) : (
              <div className="meridian-agent-question">
                <label className="meridian-form__field">
                  When
                  <select
                    className="meridian-form__input"
                    value={event}
                    onChange={(eventChange) => {
                      const choice = eventChange.currentTarget.value;
                      update({
                        event: choice,
                        matcher: isToolEvent(choice) ? matcher : undefined,
                        handler,
                      });
                    }}
                  >
                    {!Object.hasOwn(HOOK_EVENTS, event) && <option value={event}>{when}</option>}
                    {Object.entries(HOOK_EVENTS).map(([id, words]) => (
                      <option key={id} value={id}>
                        {words}
                      </option>
                    ))}
                  </select>
                </label>
                {isToolEvent(event) && (
                  <label className="meridian-form__field">
                    Matching
                    <input
                      className="meridian-form__input"
                      value={matcher ?? ""}
                      placeholder="All tools"
                      onChange={(change) =>
                        update({ event, matcher: change.currentTarget.value || undefined, handler })
                      }
                    />
                  </label>
                )}
                <label className="meridian-form__field">
                  Run
                  <select
                    className="meridian-form__input"
                    value={kind}
                    onChange={(change) => {
                      const type = change.currentTarget.value as keyof typeof HANDLER_FORMS;
                      update({
                        event,
                        matcher,
                        handler: { type, [HANDLER_FORMS[type].field]: "" },
                      });
                    }}
                  >
                    {Object.entries(HANDLER_FORMS).map(([id, option]) => (
                      <option key={id} value={id}>
                        {option.label}
                      </option>
                    ))}
                  </select>
                </label>
                {kind === "mcp_tool" && (
                  <label className="meridian-form__field">
                    Tool server
                    <input
                      className="meridian-form__input"
                      value={String(handler["server"] ?? "")}
                      onChange={(change) => setField("server", change.currentTarget.value)}
                    />
                  </label>
                )}
                <label className="meridian-form__field">
                  {form.label}
                  <input
                    className="meridian-form__input"
                    value={value}
                    onChange={(change) => setField(form.field, change.currentTarget.value)}
                  />
                </label>
                <div className="meridian-agent-inline">
                  <button
                    type="button"
                    className="meridian-link-button"
                    onClick={() => setEditing(undefined)}
                  >
                    Done
                  </button>
                  <button
                    type="button"
                    className="meridian-clickable-word"
                    onClick={() => {
                      setEditing(undefined);
                      onChange(groupHandlers(rows.filter((_, at) => at !== index)));
                    }}
                  >
                    Remove
                  </button>
                </div>
              </div>
            )}
          </div>
        );
      })}
      {onChange !== undefined && (
        <button
          type="button"
          className="meridian-link-button"
          onClick={() => {
            const handler = { type: "command", command: "" };
            setEditing(handler);
            onChange(
              groupHandlers([...rows, { event: "PreToolUse", matcher: undefined, handler }]),
            );
          }}
        >
          Add a hook
        </button>
      )}
    </section>
  );
}
