import { createContext } from "react";

/** Only the workflows screen retains its editor and open forms under the boot cover. */
export const WorkflowServiceReadyContext = createContext(true);
