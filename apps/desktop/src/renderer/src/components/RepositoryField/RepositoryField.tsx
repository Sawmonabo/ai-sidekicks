import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "../LiveAnnouncer/StandingContent.js";

/** The available project folders and the state of the list they came from. */
export interface RepositoryChoices {
  readonly options: readonly { readonly projectId: string; readonly label: string }[];
  readonly isReading: boolean;
  readonly hasFailed: boolean;
}

/** Projects usable as a run's repository. Pass a control ID when the form supplies its own label. */
export function RepositoryField(props: {
  readonly choices: RepositoryChoices;
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly controlId?: string;
}): React.JSX.Element {
  const { options, isReading, hasFailed } = props.choices;
  const field = (
    <>
      <select
        id={props.controlId}
        value={props.value}
        disabled={isReading}
        onChange={(event) => {
          props.onChange(event.target.value);
        }}
      >
        <option value="">None</option>
        {props.value !== "" && !options.some((row) => row.projectId === props.value) && (
          <option value={props.value} disabled>
            Unavailable project
          </option>
        )}
        {options.map((project) => (
          <option key={project.projectId} value={project.projectId}>
            {project.label}
          </option>
        ))}
      </select>
      <StandingContent>
        {hasFailed && (
          <small>
            <AnnouncedLine element="span" words="Couldn’t load projects" politeness="assertive" />
          </small>
        )}
      </StandingContent>
    </>
  );
  return props.controlId === undefined ? <label>Repository{field}</label> : field;
}
