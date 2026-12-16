import { randomUUID } from "node:crypto";
import type { Rectangle, WebContents } from "electron";
import * as z from "zod/mini";

const reportedBounds = z.nullable(
  z.object({
    x: z.number(),
    y: z.number(),
    width: z.number().check(z.positive()),
    height: z.number().check(z.positive()),
  }),
);

// The tools document owns the dock divider. Observe its own layout messages and preserve the
// return values and receiver of both methods. The inspected document never runs this code.
function instrumentTools(prefix: string): string {
  return `(()=>{
 const host=globalThis.InspectorFrontendHost;
 if(typeof host?.setInspectedPageBounds!=="function"||typeof host.setIsDocked!=="function")return false;
 const emit=value=>console.info(${JSON.stringify(prefix)}+JSON.stringify(value));
 let docked=true;
 for(const method of ["setIsDocked","setInspectedPageBounds"]){
  const original=host[method];
  const wrap=function(...args){
   const value=original.apply(this,args);
   if(method==="setIsDocked"){
    docked=Boolean(args[0]);
    if(!docked)emit(null);
   }else if(docked)emit(args[0]);
   return value;
  };
  host[method]=wrap;
  if(host[method]!==wrap)return false;
 }
 dispatchEvent(new Event("resize"));
 return true;
})()`;
}

/** Observe this inspector's dock only while its tools are open, reinstalling on a tools reload. */
export function observeDock(
  tools: WebContents,
  report: (bounds: Rectangle | undefined) => void,
  onUnavailable: () => void,
): () => void {
  const prefix = `preview-${randomUUID()}:`;
  let current = 0;
  let closed = false;
  function message({
    message,
  }: Electron.Event<Electron.WebContentsConsoleMessageEventParams>): void {
    if (!message.startsWith(prefix)) return;
    let value: unknown;
    try {
      value = JSON.parse(message.slice(prefix.length));
    } catch {
      onUnavailable();
      return;
    }
    const bounds = reportedBounds.safeParse(value);
    if (bounds.success) report(bounds.data ?? undefined);
  }
  function install(): void {
    const revision = ++current;
    function unavailable(): void {
      if (!closed && current === revision) onUnavailable();
    }
    void tools.executeJavaScript(instrumentTools(prefix)).then((installed: unknown) => {
      if (installed !== true) unavailable();
    }, unavailable);
  }
  tools.on("console-message", message);
  tools.on("did-finish-load", install);
  if (!tools.isLoadingMainFrame()) install();
  return () => {
    closed = true;
    tools.off("console-message", message);
    tools.off("did-finish-load", install);
  };
}
