import type {
  McpRegistryArgument,
  McpRegistryInput,
  McpRegistryTemplate,
  McpRegistryVariable,
} from "@ai-sidekicks/contracts/mcp/server";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";

/** A field has no value in React state, including when the registry offers a list. */
export type RegistryField = McpRegistryVariable | McpRegistryArgument;

/** One form's write-only values, read and cleared together at submit. */
export class HeldPairValues {
  readonly #added = new Map<string, string>();
  readonly #fields = new Map<RegistryField, RegistryControl>();
  #own: { name: HTMLInputElement; value: HTMLInputElement; check: () => boolean } | undefined;

  /** Keep only mounted fields so switching transports cannot mix their values. */
  public watch(field: RegistryField, control: RegistryControl): () => void {
    this.#fields.set(field, control);
    return () => {
      this.#fields.delete(field);
    };
  }

  /** The last pair can be submitted without pressing Add. */
  public watchPair(
    name: HTMLInputElement,
    value: HTMLInputElement,
    check: () => boolean,
  ): () => void {
    this.#own = { name, value, check };
    return () => {
      this.#own = undefined;
    };
  }

  /** Remember a pair until the form is sent or discarded. */
  public add(name: string, value: string): void {
    this.#added.set(name, value);
  }

  /** A removed pair releases its value at once. */
  public remove(name: string): void {
    this.#added.delete(name);
  }

  /** Stop at the first incomplete pair, leaving every value in its field. */
  public ready(): boolean {
    for (const control of this.#fields.values()) {
      if (!control.check()) return false;
    }
    return this.#own?.check() ?? true;
  }

  /** Take the pairs after all fields have passed their checks. */
  public take(inputs: readonly McpRegistryInput[]): Record<string, string> {
    const values = new Map<string, string>();
    for (const input of inputs) {
      const value =
        input.template === undefined ? this.#takeField(input) : this.takeTemplate(input.template);
      if (value !== "" || input.isRequired || input.template !== undefined) {
        values.set(input.name, value);
      }
    }
    for (const [name, value] of this.#added) values.set(name, value);
    this.#added.clear();
    if (this.#own) {
      const name = takeWriteOnlyValue(this.#own.name).trim();
      const value = takeWriteOnlyValue(this.#own.value);
      if (name !== "") values.set(name, value);
    }
    return Object.fromEntries(values);
  }

  /** A repeated variable is read once and substituted at every occurrence. */
  public takeTemplate(template: McpRegistryTemplate): string {
    const values = new Map(template.variables.map((field) => [field.name, this.#takeField(field)]));
    return template.parts
      .map((part) => (part.kind === "text" ? part.text : values.get(part.name)))
      .join("");
  }

  /** Fill each supplied argument in place, omitting an optional argument left blank. */
  public takeArguments(args: readonly McpRegistryArgument[]): string[] {
    return args.flatMap((argument) => {
      const value =
        argument.value === undefined
          ? this.#takeField(argument)
          : this.takeTemplate(argument.value);
      if (value === "" && !argument.isRequired) return [];
      if (argument.type === "positional") return [value];
      return [`${argument.name}=${value}`];
    });
  }

  #takeField(field: RegistryField): string {
    const control = this.#fields.get(field)!;
    control.reset();
    return takeWriteOnlyValue(control.element);
  }
}

/** A mounted field can be checked before the send clears the form. */
interface RegistryControl {
  readonly element: HTMLInputElement | HTMLSelectElement;
  readonly check: () => boolean;
  readonly reset: () => void;
}
