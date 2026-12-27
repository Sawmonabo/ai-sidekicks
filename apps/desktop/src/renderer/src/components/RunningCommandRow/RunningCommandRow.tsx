import { useLayoutEffect, useRef, useState, useSyncExternalStore } from "react";
import { BackgroundMark } from "../BackgroundMark/BackgroundMark.js";
import { Glyph } from "../Glyph/Glyph.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { useDrawnInstant } from "#renderer/hooks/useDrawnInstant.js";
import type { Clock } from "#renderer/lib/clock.js";
import { nextSecondMark, parseInstant } from "#renderer/lib/instant.js";
import type { CommandTail, LiveCommand } from "#renderer/lib/running-command.js";
import { writeScrollOffset } from "#renderer/lib/scroll/chokepoint.js";
import { formatElapsedClock } from "#renderer/lib/wire/figures.js";
import "./RunningCommandRow.css";

/** One running command, with the working list's link or the transcript's input and move control. */
export function RunningCommandRow(props: {
  readonly row: LiveCommand;
  readonly clock: Clock;
  readonly locale: string;
  readonly onShow?: () => void;
  readonly heading?: {
    readonly name: string;
    readonly originalName: string | undefined;
    readonly argument: string;
  };
  /** The transcript supplies its own output cut. The list has a scrollable tail. */
  readonly output?: React.ReactNode;
}): React.JSX.Element {
  const { row, clock, locale, onShow } = props;
  const { command } = row;
  const [opened, setOpened] = useState(true);
  const started = parseInstant(command.startedAt).epochMilliseconds;
  const now = useDrawnInstant(clock, [started], (instant) =>
    started === undefined ? Infinity : nextSecondMark(instant),
  );
  const subject = props.heading?.argument || command.name;
  const name = command.waitingInForeground ? subject : <BackgroundMark>{subject}</BackgroundMark>;
  const isList = onShow !== undefined;
  const hasTranscriptControls = !isList || command.toolCallId === undefined;
  return (
    <div className="meridian-running-command" data-list={isList || undefined}>
      <div className="meridian-running-command__line">
        {props.heading && (
          <HoverLabel text={props.heading.originalName} textRole="description">
            <span className="meridian-running-command__word">{props.heading.name}</span>
          </HoverLabel>
        )}
        <HoverLabel
          text={command.name}
          textRole={command.name === subject ? "visible-text" : "description"}
        >
          {isList && command.toolCallId !== undefined ? (
            <button type="button" className="meridian-running-command__name" onClick={onShow}>
              {name}
            </button>
          ) : (
            <span className="meridian-running-command__name">{name}</span>
          )}
        </HoverLabel>
        {started === undefined ? null : (
          <span className="meridian-running-command__elapsed">
            {formatElapsedClock(Math.max(0, now - started), locale, "live")}
          </span>
        )}
        <button type="button" onClick={row.stop}>
          Stop
        </button>
        {hasTranscriptControls && command.canMoveToBackground && !command.outputHeld ? (
          <button type="button" onClick={row.move}>
            Move to background
          </button>
        ) : null}
        <button
          type="button"
          className="meridian-running-command__disclosure"
          aria-label={"Output of " + command.name}
          aria-expanded={opened}
          onClick={() => setOpened(!opened)}
        >
          <Glyph name={opened ? "chevron-down" : "chevron-right"} />
        </button>
      </div>
      {opened ? (
        command.outputHeld ? (
          <div className="meridian-running-command__held">
            Output lands when the command ends
            {!hasTranscriptControls || !command.canMoveToBackground ? null : (
              <>
                {" "}
                ·{" "}
                <button type="button" onClick={row.move}>
                  Move to background to stream it
                </button>
              </>
            )}
          </div>
        ) : (
          (props.output ?? <OutputTail tail={row.tail} />)
        )
      ) : null}
      {hasTranscriptControls && (command.acceptsInput || command.prompt !== undefined) ? (
        <CommandInput key={command.prompt?.text} row={row} />
      ) : null}
      {row.failure === undefined ? null : (
        <div className="meridian-running-command__failure">{row.failure}</div>
      )}
    </div>
  );
}

function OutputTail({ tail }: { readonly tail: CommandTail }): React.JSX.Element | null {
  const output = useSyncExternalStore(tail.subscribe, tail.snapshot);
  const element = useRef<HTMLPreElement>(null);
  const following = useRef(true);
  useLayoutEffect(() => {
    const current = element.current;
    if (current !== null && following.current) {
      writeScrollOffset(current, "vertical", current.scrollHeight, "follow-tail");
    }
  }, [output]);
  return output === "" ? null : (
    <pre
      className="meridian-running-command__tail"
      ref={element}
      tabIndex={0}
      onScroll={(event) => {
        const { scrollTop, clientHeight, scrollHeight } = event.currentTarget;
        following.current = scrollTop + clientHeight >= scrollHeight - 1;
      }}
    >
      {output}
    </pre>
  );
}

function CommandInput({ row }: { readonly row: LiveCommand }): React.JSX.Element {
  const { command } = row;
  const field = useRef<HTMLInputElement>(null);
  return (
    <form
      className="meridian-running-command__input"
      data-waiting={command.waitingForInput || undefined}
      onSubmit={(event) => {
        event.preventDefault();
        const input = field.current;
        if (input === null) return;
        if (command.prompt !== undefined && input.value === "") return;
        row.write({ text: command.prompt === undefined ? input.value + "\n" : input.value });
        input.value = "";
      }}
    >
      {command.prompt === undefined ? null : <span>{command.prompt.text}</span>}
      <input
        ref={field}
        type={command.echoOff ? "password" : "text"}
        autoComplete="off"
        aria-label={command.prompt?.text ?? "Send input to " + command.name}
        spellCheck={false}
      />
      <button type="submit">Send</button>
      <button type="button" onClick={() => row.write({ endOfInput: true })}>
        End input
      </button>
    </form>
  );
}
