// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A machine's registration, Remote Control permission, name and certificate requests.

import type { CompiledSchemaCheck } from "../../../schema-check.js";
import type { MachineRemoteControlResponse } from "../../machine/registration.js";

/** Checks that a value is a {@link MachineRemoteControlResponse}. */
// prettier-ignore
export const validateMachineRemoteControlResponse: CompiledSchemaCheck<MachineRemoteControlResponse> = /* @__PURE__ */ Object.assign(function (this: any, data: any, {instancePath="", parentData, parentDataProperty, rootData=data, dynamicAnchors={}}: any = {}): data is MachineRemoteControlResponse {let vErrors: any = null;let errors: any = 0;const evaluated0: any = validateMachineRemoteControlResponse.evaluated;if(evaluated0.dynamicProps){evaluated0.props = undefined;}if(evaluated0.dynamicItems){evaluated0.items = undefined;}if(errors === 0){if(data && typeof data == "object" && !Array.isArray(data)){let missing0: any;if((data.enabled === undefined) && (missing0 = "enabled")){validateMachineRemoteControlResponse.errors = [{instancePath,schemaPath:"#/required",keyword:"required",params:{missingProperty: missing0}}];return false;}else {const _errs1: any = errors;for(const key0 in data){if(!(key0 === "enabled")){validateMachineRemoteControlResponse.errors = [{instancePath,schemaPath:"#/additionalProperties",keyword:"additionalProperties",params:{additionalProperty: key0}}];return false;break;}}if(_errs1 === errors){if(data.enabled !== undefined){if(typeof data.enabled !== "boolean"){validateMachineRemoteControlResponse.errors = [{instancePath:instancePath+"/enabled",schemaPath:"#/properties/enabled/type",keyword:"type",params:{type: "boolean"}}];return false;}}}}}else {validateMachineRemoteControlResponse.errors = [{instancePath,schemaPath:"#/type",keyword:"type",params:{type: "object"}}];return false;}}validateMachineRemoteControlResponse.errors = vErrors;return errors === 0;}, { evaluated: {"props":true,"dynamicProps":false,"dynamicItems":false} as any });
