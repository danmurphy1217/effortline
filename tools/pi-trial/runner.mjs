// Development-only pi harness for the D11 trial. Nothing here ships.
//
// Rust drives this process over stdin and stdout, one JSON object per line. Rust owns the system
// prompt, the tool definition, the tool itself, and all athlete data; this process only runs
// pi's agent loop. Its only network peer is the model server on 127.0.0.1.
//
// In:  {"type":"turn","system_prompt":...,"tools_json":"[...]","max_tool_calls":n,
//       "history":[{"role":"user"|"assistant","text":...}],"message":...,
//       "temperature":...,"max_tokens":...}
//      {"type":"tool_result","call_id":...,"ok":true|false,"text":...}
// Out: {"type":"tool_call","call_id":...,"name":...,"arguments":"{...}"}
//      {"type":"turn_end","reply":string|null,"error":string|null}
// `error` reports a model or server failure; an empty reply is "" with no error.

import { createInterface } from "node:readline";
import { Agent } from "@earendil-works/pi-agent-core";
import { createModels, createProvider } from "@earendil-works/pi-ai";
import { openAICompletionsApi } from "@earendil-works/pi-ai/api/openai-completions.lazy";


const baseUrl = process.argv[2];
if (!/^http:\/\/127\.0\.0\.1:\d+\/v1$/.test(baseUrl ?? "")) {
  process.stderr.write("usage: runner.mjs http://127.0.0.1:<port>/v1\n");
  process.exit(2);
}

const PROVIDER = "effortline-local";
const MODEL_ID = "local";
const model = {
  id: MODEL_ID,
  name: "Effortline local chat model",
  api: "openai-completions",
  provider: PROVIDER,
  baseUrl,
  reasoning: false,
  input: ["text"],
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
  // pi keeps a fixed 4,096-token safety margin below the context window, so the server runs
  // with 8,192 tokens; prompts here are far shorter.
  contextWindow: 8192,
  maxTokens: 4096,
  compat: {
    supportsDeveloperRole: false,
    supportsReasoningEffort: false,
    supportsStore: false,
    maxTokensField: "max_tokens",
    thinkingFormat: "chat-template",
    chatTemplateKwargs: { enable_thinking: false },
  },
};
const models = createModels();
models.setProvider(
  createProvider({
    id: PROVIDER,
    name: "Effortline local model server",
    baseUrl,
    // The OpenAI client needs a key; llama-server ignores it unless started with --api-key.
    auth: { apiKey: { name: "none", resolve: async () => ({ auth: { apiKey: "local" } }) } },
    models: [model],
    api: openAICompletionsApi(),
  }),
);
const resolvedModel = models.getModel(PROVIDER, MODEL_ID);

const send = (value) => process.stdout.write(`${JSON.stringify(value)}\n`);

// Lines from Rust, consumed in order.
const lines = [];
const waiters = [];
createInterface({ input: process.stdin }).on("line", (line) => {
  const waiter = waiters.shift();
  if (waiter) waiter(line);
  else lines.push(line);
});
const nextMessage = async () =>
  JSON.parse(lines.length > 0 ? lines.shift() : await new Promise((resolve) => waiters.push(resolve)));

const zeroUsage = {
  input: 0,
  output: 0,
  cacheRead: 0,
  cacheWrite: 0,
  totalTokens: 0,
  cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};

function historyMessage({ role, text }, timestamp) {
  if (role === "user") return { role, content: text, timestamp };
  return {
    role: "assistant",
    content: [{ type: "text", text }],
    api: "openai-completions",
    provider: PROVIDER,
    model: MODEL_ID,
    usage: zeroUsage,
    stopReason: "stop",
    timestamp,
  };
}

async function runTurn(turn) {
  let toolCalls = 0;
  // Rust owns the tool definitions; each call goes back to Rust to run.
  const tools = JSON.parse(turn.tools_json).map(({ function: spec }) => ({
    name: spec.name,
    label: spec.name,
    description: spec.description,
    parameters: spec.parameters,
    executionMode: "sequential",
    execute: async (callId, params) => {
      send({ type: "tool_call", call_id: callId, name: spec.name, arguments: JSON.stringify(params ?? {}) });
      const result = await nextMessage();
      if (result.type !== "tool_result" || result.call_id !== callId) {
        throw new Error("unexpected message from Rust");
      }
      if (!result.ok) throw new Error(result.text);
      return { content: [{ type: "text", text: result.text }], details: {} };
    },
  }));
  const agent = new Agent({
    initialState: {
      systemPrompt: turn.system_prompt,
      model: resolvedModel,
      thinkingLevel: "off",
      tools,
      messages: turn.history.map((message, index) => historyMessage(message, index)),
    },
    streamFn: (streamModel, context, options) =>
      models.streamSimple(streamModel, context, {
        ...options,
        temperature: turn.temperature,
        maxTokens: turn.max_tokens,
      }),
    identity: { attribution: null },
    toolExecution: "sequential",
    beforeToolCall: async () => {
      toolCalls += 1;
      if (toolCalls > turn.max_tool_calls) {
        return { block: true, reason: "tool call limit reached", terminate: true };
      }
    },
  });
  await agent.prompt(turn.message);
  const last = [...agent.state.messages].reverse().find((message) => message.role === "assistant");
  if (!last || last.stopReason === "error" || last.stopReason === "aborted") {
    return { reply: null, error: last?.errorMessage ?? "no assistant reply" };
  }
  const reply = last.content
    .filter((block) => block.type === "text")
    .map((block) => block.text)
    .join("")
    .trim();
  return { reply, error: null };
}

for (;;) {
  const message = await nextMessage();
  if (message.type !== "turn") {
    send({ type: "turn_end", reply: null, error: `unexpected ${message.type}` });
    continue;
  }
  try {
    const { reply, error } = await runTurn(message);
    send({ type: "turn_end", reply, error });
  } catch (failure) {
    send({ type: "turn_end", reply: null, error: String(failure?.message ?? failure) });
  }
}
