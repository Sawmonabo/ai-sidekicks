import type {
  McpRegistryArgument,
  McpRegistryInput,
  McpRegistryServer,
  McpRegistryTemplate,
  McpServerConfigView,
  McpTransport,
  McpWritableBindingRef,
} from "@ai-sidekicks/contracts/mcp/server";

/** How a server runs, in the form's choice. */
export type McpServerRunKind = "command" | "address";

/** The transports for a server reached at an address. */
export type McpAddressTransport = Exclude<McpTransport, "stdio">;

/** A form seed contains only the registry declaration or the service's redacted reading. */
export interface ServerDraft {
  readonly name: string;
  readonly runKind: McpServerRunKind;
  readonly addressTransport?: McpAddressTransport;
  readonly command: string;
  readonly argumentLines: string;
  readonly arguments?: readonly McpRegistryArgument[];
  readonly address: string;
  readonly addressTemplate?: McpRegistryTemplate;
  readonly environmentVariables: readonly McpRegistryInput[];
  readonly headers: readonly McpRegistryInput[];
  readonly edit?: {
    readonly binding: McpWritableBindingRef;
    readonly hasSecretArgs: boolean;
    readonly config: Exclude<McpServerConfigView, { transport: "ws" | "unknown" }>;
  };
}

/** The starting point for a hand-written declaration. */
export const EMPTY_SERVER_DRAFT: ServerDraft = {
  name: "",
  runKind: "command",
  command: "",
  argumentLines: "",
  address: "",
  environmentVariables: [],
  headers: [],
};

/** A change keeps the binding identity, including the distribution of a project. */
export function editServerDraft(
  binding: McpWritableBindingRef,
  config: Exclude<McpServerConfigView, { transport: "ws" | "unknown" }>,
  hasSecretArgs: boolean,
): ServerDraft {
  const base = {
    ...EMPTY_SERVER_DRAFT,
    name: binding.serverName,
    edit: { binding, config, hasSecretArgs },
  };
  return config.transport === "stdio"
    ? { ...base, command: config.command, argumentLines: config.args?.join("\n") ?? "" }
    : { ...base, runKind: "address", address: config.url, addressTransport: config.transport };
}

/** Keep the publisher's argument order and template fields until the form is sent. */
export function serverDraftOf(server: McpRegistryServer): ServerDraft {
  const base = {
    ...EMPTY_SERVER_DRAFT,
    name: server.title ?? server.name,
    environmentVariables: server.environmentVariables,
  };
  const [registryPackage] = server.packages ?? [];
  if (registryPackage !== undefined) {
    return {
      ...base,
      command: registryPackage.runtimeHint ?? "",
      arguments: [
        ...(registryPackage.runtimeArguments ?? []),
        {
          type: "positional",
          value: { parts: [{ kind: "text", text: registryPackage.identifier }], variables: [] },
          isRequired: true,
          isSecret: false,
        },
        ...(registryPackage.packageArguments ?? []),
      ],
    };
  }
  const [remote] = server.remotes ?? [];
  if (remote === undefined) return base;
  return {
    ...base,
    runKind: "address",
    addressTransport: remote.type === "sse" ? "sse" : "http",
    address: templateText(remote.url),
    ...(remote.url.variables.length > 0 ? { addressTemplate: remote.url } : {}),
    headers: remote.headers ?? [],
  };
}

/** Draw the publisher's template with its variable names before anything is entered. */
export function templateText(template: McpRegistryTemplate): string {
  return template.parts
    .map((part) => (part.kind === "text" ? part.text : `{${part.name}}`))
    .join("");
}

/** How a registry result runs, as its row says it. */
export function registryRunWords(server: McpRegistryServer): string {
  return [
    ...((server.packages ?? []).length > 0 ? ["Runs as a package"] : []),
    ...((server.remotes ?? []).length > 0 ? ["Reached at an address"] : []),
  ].join(" · ");
}
