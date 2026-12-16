/** A version selected in one tab and opened in the other without changing the saved filters. */
export interface WorkflowVersionsHandoff {
  readonly definitionId: string;
  readonly versionId: string;
  readonly versionNumber: number;
}
