import { Fragment, useContext } from "react";

import { RunningCommandRow } from "#renderer/components/RunningCommandRow/RunningCommandRow.js";
import { StatusDot } from "#renderer/components/StatusDot/StatusDot.js";
import { opensCommand, RunningCommandsContext } from "#renderer/store/session/commands.js";
import { fileLabels } from "#renderer/store/session/mentions.js";
import { ToolFile } from "../../rows/ToolFile.js";
import { ToolLine } from "../../rows/ToolLine.js";
import { toolRowHeadingOf } from "../../rows/tool-heading.js";
import type { ReadStretch } from "../read-stretches.js";

/** One link per distinct file, with each underlying call available on opening. */
export function ReadStretchRow({
  stretch,
  changingRowIds,
  onToggle,
}: {
  readonly stretch: ReadStretch;
  readonly changingRowIds: ReadonlySet<string>;
  readonly onToggle: () => void;
}): React.JSX.Element {
  const { members, openedKeys } = stretch;
  const open = openedKeys.length > 0;
  const commands = useContext(RunningCommandsContext)?.rows;
  const active = open
    ? undefined
    : commands?.filter(({ command }) =>
        members.some(({ row }) => !row.commandEnd && opensCommand(row, command)),
      );
  const files = new Map(members.map(({ file }) => [file.path, file]));
  const labels = fileLabels(files.keys());
  const headings = members.map(({ row }) => toolRowHeadingOf(row, changingRowIds.has(row.id)));
  const running = headings.findLast((item) => item.startedAt !== undefined);
  const status = running ?? headings.findLast((item) => item.failed);
  return (
    <div className="meridian-transcript-reads">
      <ToolLine
        word="Read"
        family={undefined}
        server={undefined}
        subject={Array.from(files, ([path, file], index) => (
          <Fragment key={path}>
            {index === 0 ? null : " "}
            <ToolFile file={file} label={labels.get(path) ?? path} cell={undefined} />
          </Fragment>
        ))}
        failed={status?.failed ?? false}
        changes={running ? <StatusDot state="running" /> : undefined}
        elapsed={status?.elapsed}
        startedAt={running?.startedAt}
        open={open}
        onToggle={onToggle}
        controls={
          active?.length
            ? active.map((command) => (
                <RunningCommandRow
                  key={command.command.commandId}
                  row={command}
                  argument={command.command.name}
                  output={null}
                  renderTranscript={(name, output, controls) => (
                    <div>
                      {name}
                      {output}
                      {controls}
                    </div>
                  )}
                />
              ))
            : undefined
        }
      />
    </div>
  );
}
