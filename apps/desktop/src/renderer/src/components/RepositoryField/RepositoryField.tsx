/** The available project folders and the state of the list they came from. */
export interface RepositoryChoices {
  readonly options: readonly { readonly projectId: string; readonly label: string }[];
  readonly isReading: boolean;
  readonly hasFailed: boolean;
}

/** Projects usable as a run's repository, from the window's shared list. */
export function RepositoryField(props: {
  readonly choices: RepositoryChoices;
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly label?: string;
}): React.JSX.Element {
  const { options, isReading, hasFailed } = props.choices;
  return (
    <label>
      {props.label ?? "Repository"}
      <select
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
      {hasFailed && <small role="alert">Couldn’t load projects</small>}
    </label>
  );
}
