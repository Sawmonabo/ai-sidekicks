// Claude Code loads this module inside the terminal. It has no Node or desktop APIs.
import type { EngineInterface, On, Timer, ToolSpec } from "claude-code";

const PANE = "sidekicks";
const UNAVAILABLE = "The Sidekicks app is not running.";
const INTEROP = "This terminal cannot start Windows programs. Turn WSL interop back on.";
// The installer supplies both paths when publishing for a separate distribution profile.
const terminal: { runFolder?: string; program: string } = { program: "sidekicks" };
const ACTIVITY = {
  running: "Working",
  waiting: "Waiting on you",
  done: "Done",
  failed: "Failed",
  idle: "Idle",
} as const;

type Agent = { name: string; provider: string; state: keyof typeof ACTIVITY };
type Session = Omit<Agent, "name"> & { id: string; title?: string; agents: Agent[] };
type Overview = {
  revision: number;
  sessions: Session[];
  remoteControl: { state: "on" | "off" };
};
type Registration = { entry: string; tools: ToolSpec[]; instructions: string };
type Answer = { pending: string } | { result: string };

class Refusal extends Error {
  constructor(
    readonly status: number,
    reason: string,
  ) {
    super(reason);
  }
}

async function runDirectory($: EngineInterface): Promise<string> {
  if (terminal.runFolder) return terminal.runFolder;
  const { platform } = await $.session.info();
  if (platform === "windows") {
    const local = await $.env.get("LOCALAPPDATA");
    if (local) return `${local}/ai-sidekicks/run`;
  } else {
    const runtime = platform !== "macos" && (await $.env.get("XDG_RUNTIME_DIR"));
    if (runtime) return `${runtime}/ai-sidekicks`;
    const home = await $.env.get("HOME");
    if (home) return `${home}/.ai-sidekicks/run`;
  }
  throw new Error(UNAVAILABLE);
}

async function post<T>($: EngineInterface, path: string, data: object): Promise<T> {
  const directory = await runDirectory($);
  for (let attempt = 0; ; attempt++) {
    const address = (await $.fs.read(`${directory}/bridge.address`)).trim();
    if (!address) throw new Error(UNAVAILABLE);
    const token = (await $.fs.read(`${directory}/daemon.token`)).trim();
    const reply = await $.http.fetch(`http://bridge/${path}`, {
      method: "POST",
      socketPath: address,
      headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
      body: JSON.stringify(data),
      redirect: "manual",
      timeoutMs: path === "session.start" || path === "session.receive" ? 3000 : 15000,
    });
    if (reply.status === 401 && attempt === 0) continue;
    if (!reply.ok) throw new Refusal(reply.status, JSON.parse(reply.text).error);
    return JSON.parse(reply.text);
  }
}

function failure(error: unknown): string {
  return error instanceof Refusal ? error.message : UNAVAILABLE;
}

async function overview($: EngineInterface, afterRevision: number): Promise<Overview> {
  try {
    return await post<Overview>($, "session.overview.read", { afterRevision });
  } catch (error) {
    if (error instanceof Refusal || (await $.session.info()).platform !== "wsl") throw error;
    const started = await $.process.run([terminal.program, "daemon", "bridge"]);
    if (started.exitCode !== 0) {
      if (started.stderr.startsWith("This terminal cannot start Windows programs")) {
        throw new Refusal(503, INTEROP);
      }
      throw error;
    }
    return post<Overview>($, "session.overview.read", { afterRevision });
  }
}

/** Registers a read-only pane and forwards only calls that passed the terminal's permission check. */
export function register(on: On): void {
  let session: { sessionId: string; cwd: string; provider: string } | undefined;
  let registration: Registration | undefined;
  let connecting: Promise<Registration> | undefined;
  const tools = new Map<string, string>();
  let isOpen = false;
  let reading = false;
  let retry: Timer | undefined;
  let current: Overview | undefined;
  let unavailable: string | undefined;
  const errors = new Map<string, string>();

  function connect($: EngineInterface): Promise<Registration> {
    // A replacement entry retires its predecessor. Calls racing a restart share one new entry.
    connecting ??= registerTools($).finally(() => {
      connecting = undefined;
    });
    return connecting;
  }

  async function registerTools($: EngineInterface): Promise<Registration> {
    if (!session) throw new Error(UNAVAILABLE);
    const registered = await post<Registration>($, "session.start", session);
    const offered = new Map<string, string>();
    for (const spec of registered.tools) {
      const { tool } = await $.tool.register(spec);
      offered.set(tool, spec.name);
    }
    tools.clear();
    for (const [tool, name] of offered) tools.set(tool, name);
    registration = registered;
    $.ui.invalidate("prompt.context");
    return registered;
  }

  on("session.start", async ($, event, next) => {
    if (!event.isInteractive || (await $.session.info()).isHosted) return next(event);
    session = { sessionId: await $.session.id(), cwd: event.cwd, provider: "claude" };
    await $.command.register({
      name: PANE,
      description: "Show or hide Sidekicks sessions",
      isTerminalOnly: true,
    });
    try {
      await connect($);
    } catch (error) {
      // The command stays available even while the app is closed.
      if (error instanceof Refusal) $.ui.log(error.message);
    }
    return next(event);
  });

  on("prompt.context", async ($, event, next) => {
    const context = await next(event);
    if (!registration) return context;
    const block = { name: PANE, text: registration.instructions };
    return { ...context, blocks: [...context.blocks, block] };
  });

  on("tool.run", { tool: /^mcp__sidekicks__/ }, async ($, event, next) => {
    const {
      tool,
      tool_use_id: toolCallId,
      agentId: _agentId,
      requestMeta: _requestMeta,
      ...args
    } = event;
    const name = tools.get(tool);
    if (!name || !registration) return next(event);
    if (next.origin.plugin !== "engine" || !toolCallId) {
      return { deny: "Only a terminal session can use this tool." };
    }
    try {
      const mode = await $.state.get({ plugin: "engine", key: "mode" });
      const request = { name, arguments: args, toolCallId, permissionMode: mode.value };
      let { entry } = registration;
      let answer: Answer;
      try {
        answer = await post<Answer>($, "tool.run", { entry, ...request });
      } catch (error) {
        // Only an expired entry is known to have run nothing. A lost reply is never retried.
        if (!(error instanceof Refusal) || error.status !== 410) throw error;
        entry = registration.entry === entry ? (await connect($)).entry : registration.entry;
        answer = await post<Answer>($, "tool.run", { entry, ...request });
      }
      while ("pending" in answer) {
        next.signal.throwIfAborted();
        answer = await post<Answer>($, "tool.wait", { entry, pending: answer.pending });
      }
      return { result: answer.result };
    } catch (error) {
      return { deny: failure(error) };
    }
  });

  on("session.receive", { origin: { kind: "peer" } }, async ($, event, next) => {
    if (session && !event.agentId) {
      try {
        await post($, "session.receive", { sessionId: session.sessionId, text: event.text });
      } catch (error) {
        if (error instanceof Refusal) $.ui.log(error.message);
      }
    }
    return next(event);
  });

  async function read($: EngineInterface): Promise<void> {
    if (reading || !isOpen) return;
    reading = true;
    try {
      const result = await overview($, current?.revision ?? 0);
      if (!isOpen) return;
      const connected = current !== undefined;
      current = result;
      unavailable = undefined;
      for (const id of errors.keys()) {
        if (!result.sessions.some((session) => session.id === id)) errors.delete(id);
      }
      if (!connected && !registration) {
        try {
          await connect($);
        } catch (error) {
          $.ui.log(failure(error));
        }
      }
    } catch (error) {
      if (!isOpen) return;
      current = undefined;
      unavailable = failure(error);
    } finally {
      reading = false;
    }
    if (!isOpen) return;
    $.ui.invalidate("ui.render");
    if (unavailable) {
      retry = $.clock.after(10000, () => void read($));
    } else {
      void read($);
    }
  }

  on("command.run", { command: PANE }, async ($, event, next) => {
    if (!session) return next(event);
    if (isOpen) {
      await $.ui.close({ id: PANE });
    } else {
      const opened = await $.ui.open({ id: PANE, title: "Sidekicks" });
      if (!opened.isPlaced) return { text: opened.reason };
      isOpen = true;
      void read($);
    }
    return { text: "" };
  });

  on("ui.close", { id: PANE }, async ($, event, next) => {
    await next(event);
    isOpen = false;
    retry?.cancel();
    current = undefined;
    unavailable = undefined;
    errors.clear();
  });

  async function open($: EngineInterface, id: string): Promise<void> {
    errors.delete(id);
    try {
      const result = await $.process.run([terminal.program, "open", `sidekicks://session/${id}`]);
      if (result.exitCode !== 0) {
        throw new Error(result.stderr.trim() || `sidekicks exited with code ${result.exitCode}`);
      }
    } catch (error) {
      const message = error instanceof Error ? error.message : String(error);
      errors.set(id, `Couldn't open the app: ${message}`);
    }
    $.ui.invalidate("ui.render");
  }

  on("ui.render", { component: "Pane", requestId: PANE }, ($, event) => {
    const { Box, Text, Button } = $.ui.resolve(event);
    if (!current) return <Text>{unavailable ?? "Loading…"}</Text>;
    return (
      <Box flexDirection="column">
        {current.sessions.map(({ id, title, provider, state, agents }) => (
          <Box key={id} flexDirection="column">
            <Box>
              <Text>
                {title ?? "Untitled"} · {provider} · {ACTIVITY[state]}{" "}
              </Text>
              <Button key={id} label="Open in app" onPress={() => open($, id)} />
            </Box>
            {errors.has(id) && <Text color="error">{errors.get(id)}</Text>}
            {agents.map((agent) => (
              <Text key={agent.name}>
                {"  "}
                {agent.name} · {agent.provider} · {ACTIVITY[agent.state]}
              </Text>
            ))}
          </Box>
        ))}
        <Text>Remote Control · {current.remoteControl.state === "on" ? "On" : "Off"}</Text>
      </Box>
    );
  });
}
