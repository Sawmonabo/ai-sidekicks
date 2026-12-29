// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// Voice, as a window drives it through the daemon: which session voice is on in, and its two mechanisms, dictation into the composer and a spoken call with the provider.

import type { CompiledSchemaCheck } from "../../schema-check.js";
import type { VoiceKind } from "../voice.js";

// prettier-ignore
const schema290: any = {"description":"A kind of voice a provider offers, which its section declares: the composer starts the\nmatching method, `voice.dictation.start` or `voice.call.start`.","type":"string","enum":["dictation","call"]};
/** Checks that a value is a {@link VoiceKind}. */
// prettier-ignore
export const validateVoiceKind: CompiledSchemaCheck<VoiceKind> = /* @__PURE__ */ Object.assign(function (this: any, data: any, {instancePath="", parentData, parentDataProperty, rootData=data, dynamicAnchors={}}: any = {}): data is VoiceKind {let vErrors: any = null;let errors: any = 0;const evaluated0: any = validateVoiceKind.evaluated;if(evaluated0.dynamicProps){evaluated0.props = undefined;}if(evaluated0.dynamicItems){evaluated0.items = undefined;}if(typeof data !== "string"){validateVoiceKind.errors = [{instancePath,schemaPath:"#/type",keyword:"type",params:{type: "string"}}];return false;}if(!((data === "dictation") || (data === "call"))){validateVoiceKind.errors = [{instancePath,schemaPath:"#/enum",keyword:"enum",params:{allowedValues: schema290.enum}}];return false;}validateVoiceKind.errors = vErrors;return errors === 0;}, { evaluated: {"dynamicProps":false,"dynamicItems":false} as any });
