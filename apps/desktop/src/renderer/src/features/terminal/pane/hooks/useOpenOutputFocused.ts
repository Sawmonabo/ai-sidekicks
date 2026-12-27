import { useCallback, useEffect, useState } from "react";

import type { TerminalId } from "@ai-sidekicks/contracts/terminal";
import type { ShellHistory } from "../history.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { XtermTerminalAdapter } from "../../emulator/xterm/adapter.js";
import type { ShellOutputSink } from "../output-writer.js";
import type { TakeShellFocus } from "./useShellFocus.js";

/** Keep one stream across focus changes. The shell list and the open reply can race. */
export function useOpenOutputFocused(
  openOutput: (sink: ShellOutputSink) => Unsubscribe,
  takeFocus: TakeShellFocus | undefined,
  history: ShellHistory,
  terminalId: TerminalId,
): {
  readonly adapter: XtermTerminalAdapter | undefined;
  readonly attach: (adapter: XtermTerminalAdapter) => Unsubscribe;
} {
  const [adapter, setAdapter] = useState<XtermTerminalAdapter>();
  const attach = useCallback(
    (mounted: XtermTerminalAdapter) => {
      mounted.restoreHistoryPosition(history.scroll.get(terminalId));
      const stop = openOutput(mounted);
      setAdapter(mounted);
      return () => {
        history.scroll.set(terminalId, mounted.historyPosition);
        setAdapter(undefined);
        stop();
      };
    },
    [openOutput, history, terminalId],
  );
  useEffect(() => {
    if (adapter && takeFocus?.()) adapter.focus();
  }, [adapter, takeFocus]);
  return { adapter, attach };
}
