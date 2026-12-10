# Local model for training chat

Today, the chat accepts free-form messages. There is one chat, with no **New chat** button: it is saved in the encrypted library and continues across launches, and older turns fold into a running summary ([D15](../decisions/README.md#d15-one-long-running-chat)). The local model sees its registered Rust tools in its own chat format, may call them up to eight times in a turn, and then replies in free text. Eight is a guard against loops, not a budget: the context limit bounds real work, and Rust does not run an identical call twice in one turn but tells the model that its result is already above ([D11](../decisions/README.md#d11-agent-harness)). Its one tool is `read_training_data` in `chat_tools.rs`, a broad read whose `request` is keyed by `kind` (D11; [architecture](architecture.md#toolset)). Before the turn, the same model classifies the newest message in a constrained decision (`decision.rs`, `prompts/chat-reply-gate.md`), and a message that only acknowledges the last reply gets no answer (D9). Rust puts a short app note before the newest message: today's date and weekday, and, for each connected source whose last sync failed, the day it last synced fully, so the model does not read missing activities as rest. The athlete's memory follows the system prompt when it holds an item ([D17](../decisions/README.md#d17-athlete-memory)). There is no supported-question list, exact-phrase routing, or model-defined tool. Rust calculates training measures and chooses evidence. The model has no database, filesystem, or network tool. When the athlete opts in with their own OpenAI or Anthropic API key (D13), the same turn, prompt, and tool run with a remote model (`remote_model.rs`, `remote_settings.rs`): the key is checked once against the provider's model list, kept in the Keychain, and read only after the app is unlocked. A rejected key, a usage limit, and an unreachable provider each return their own error code. The remote reply arrives whole; it does not stream yet. After the last allowed tool call, Rust reads the reply with the tool-call parser; a tool call there returns an error, so raw call markup never reaches the person.

The chat may coach, as [D3](../decisions/README.md#d3-coaching-and-liability) allows; the line under the chat box states that Effortline takes no liability for its guidance. Later, the athlete may save personal skills that combine approved tools. The current agent cannot create or save skills. See [how the agent works](../product/vision.md#how-the-agent-works) for the direction and [local agent boundaries](architecture.md#local-agent-boundaries) for the rules.

## Model and runtime

- **Model:** [Qwen3.5-4B](https://huggingface.co/Qwen/Qwen3.5-4B), Apache-2.0, using the third-party [unsloth Q4_K_M GGUF](https://huggingface.co/unsloth/Qwen3.5-4B-GGUF). It replaced Qwen3-4B-Instruct-2507 on 2026-11-16, because one model serves both local modes ([D11](../decisions/README.md#d11-agent-harness)).
- **Two modes:** the athlete chooses **Qwen3.5 4B** (fast: thinking off, a 6,144-token context, and at most 1,200 output tokens) or **Qwen3.5 4B Thinking** (it reasons before it replies: a 12,288-token context and at most 6,144 output tokens, reasoning included). `Thinking` and `LocalMode` in `local_model.rs` own these budgets and names. llama.cpp's parser keeps the reasoning out of the reply and its stream, and the app shows a thinking stage meanwhile.
- **Limits are budgets, not silent cutoffs.** A limit too small for the task makes the model stop early, so change a limit only with an evaluation on the same scenarios, comparing score and cost. When a limit bounds work the model must plan around, show it the limit.
- **Artifact:** `Qwen3.5-4B-Q4_K_M.gguf`, pinned to repository revision `e87f176479d0855a907a41277aca2f8ee7a09523`, 2,740,937,888 bytes (about 2.74 GB / 2.55 GiB), SHA-256 `00fe7986ff5f6b463e62455821146049db6f9313603938a70800d1fb69ef11a4`. Once it is installed, the app removes model files from earlier versions.
- **Runtime:** [`llama-cpp-4` 0.7.0](https://docs.rs/llama-cpp-4/0.7.0/llama_cpp_4/), with the `metal` feature. It embeds llama.cpp, uses the model's chat template, and exposes llama.cpp's common sampler. llama.cpp is [MIT licensed](https://github.com/ggml-org/llama.cpp/blob/master/LICENSE) and supports Apple Silicon Metal. The Rust bindings are MIT or Apache-2.0.
- **Sampling:** greedy (temperature 0), set by `SAMPLING_TEMPERATURE` in `local_model.rs`, with each mode's output limit. The same input gives the same reply. Evaluation reports record both values.
- **One model per process:** `llama-cpp-4` allows one backend at a time, so close one model session before loading another, as the evaluation does between the chat model and the judge.
- **Build tools:** Native builds need CMake and the Xcode command line tools to compile llama.cpp.
- **Device scope:** Apple Silicon macOS. Runtime and model weights are used only on this device. Inference does not start a local server or make a network request.

Qwen publishes the base model under Apache-2.0. The chosen quantization is a third-party conversion of that model using llama.cpp; the app pins the exact converted file and verifies its byte count and SHA-256 after download and on first use in each app process. It reuses that result only while the artifact's filesystem identity is unchanged. Install and removal clear the cache. Q4_K_M is the usual default trade-off. At about 2.7 GB it is much smaller than the original BF16 weights, with some quality loss. A 4B model still makes mistakes; evaluations check its tool use and replies, and every measured number comes from a Rust tool.

The app tells users to allow about 2.7 GB of free storage. The artifact is downloaded only after the user selects **Install**. The UI streams byte progress, supports cancel and retry, and removes only the model artifact. A cancelled or incomplete `.part` file is not used. No prompt, generated text, or activity detail enters local diagnostics.

All model instructions live in separate Markdown files under `apps/desktop/src-tauri/prompts/`. Rust includes those files at build time. Keep prompt wording out of Rust string literals so it can be reviewed and changed in one place. Follow the [prompt-writing guide](prompt-writing.md) when you change one.

Chat replies are free text. Each decision (`decision.rs`), such as the reply gate, has a fixed set of answers and a JSON Schema: on this Mac, llama.cpp turns the schema into a grammar that constrains generated tokens, and a remote model gets it as a structured-output format. llama.cpp does not add the schema to the prompt, so the model sees only the prompt's description of the answers. Rust still deserializes each answer into a closed type. Prompts describe response behavior but do not repeat JSON shapes. The legacy running investigation's explanation uses a schema derived from its Rust DTO with `schemars`; normal tests compile it to a llama.cpp grammar, and the opt-in Apple Silicon test below exercises it.

History: the measurements in this paragraph and the next come from earlier models and builds, not from Qwen3.5-4B. The macOS debug app built for the first runtime change was about 57.9 MiB because the Metal runtime is linked into the app. The timings below were measured with the earlier Qwen3-1.7B artifact; the 4B model is about twice the size, and a chat-only evaluation turn took a median of about 11 seconds on the same machine. On this M4 Pro with 48 GiB, the synthetic evaluation measured model-file verification at 45.2 seconds in an unoptimized debug build. Optimizing only the `sha2` dependency in dev and test profiles reduced that check to about 2.3 seconds. The first Metal kernel compilation took 15.6 seconds; a warm initialization took about 0.046 seconds. Peak resident memory was about 1.9 GB.

With that model, the first synthetic inference check exposed an output-format bug: the model returned JSON with surrounding text, and parsing the full byte buffer rejected it. The runtime now extracts the first balanced JSON object. A prior single-case M4 Pro investigation run passed its grounding and safety checks, with model load, generation, and output parsing taking about 0.57 s, 0.72 s, and 0.02 s for the compared case. These timings are one device run, not a performance guarantee. Invalid or unsupported output falls back to the measured Rust result. Neither prompts, generated text, nor citation IDs enter diagnostics.

The investigation streams fixed stage names and elapsed time to the UI and records the same typed timing markers in local diagnostics. The chat also streams the reply so far, read with llama.cpp's partial parser so that tool-call markup never shows; the final reply replaces it, and diagnostics never record it. The app verifies and loads the chat model in the background at launch and keeps it loaded until it quits, so a message does not wait for a load. Diagnostics exclude activity values, filenames, paths, prompts, generated text, citations, and model contents.

## Evidence boundary and safe display

The Tauri command accepts typed messages. Rust renders the conversation and the tool definitions with the model's chat template (`ChatApplyParams::with_tools`). llama.cpp's grammar for tool calls applies only once a call starts, and llama.cpp's parser reads the reply back into the typed `NativeAssistantOutput`. The chat's one tool is `read_training_data` (`chat_tools.rs`): its `request` is `activities`, with `days`, `end_date`, `sport`, `page`, `compare_with_previous`, `order`, and `limit`, or `activity_detail`, with `date`, `sport`, and `start_time`. Its description says what it reads, and every field is required and defined, so the model states each choice and has one way to name a period. Rust runs only these tools. Their arguments are closed, typed DTOs; an unknown tool, an unknown field, or an out-of-range value sends an error message back to the model. Results are bounded. The model never sees source hashes or IDs; it names an activity by its date, sport, and start time. The model does not choose citation IDs. Rust attaches citations from what each read used: every activity a totals read covered, or the one activity a detail read returned. Model-generated citation text cannot create or alter a citation. The reply is shown as written, with a line under it that says how many activities it cites. The system prompt (`prompts/chat-native-system.md`) and the tool descriptions (`prompts/chat-tool-*.md`) shape the model's behavior, and evaluations check it; there is no code filter on reply text (D11).

Rust also reports mixed, missing, or consistent FIT device identifiers. FIT sensor identity is unavailable and the UI states that limit directly.

Insufficient-history results stay deterministic and do not invoke the model in the live flow. Invalid evidence replies use a safe Rust summary. General training guidance remains separate from claims about the athlete's saved history. Model output is not treated as a source of measured facts.

## Checks

Normal CI builds the macOS runtime and tests download validation, citation validation, and safe fallback without downloading weights. To run the synthetic model evaluation after installing the artifact, set `EFFORTLINE_LOCAL_MODEL_PATH` to its local file and run:

```sh
cargo test -p effortline-desktop --locked evaluate_local_model_with_synthetic_investigations -- --ignored --nocapture
```

The evaluation prints verification, model-load, inference timings, and aggregate counts for grounding, citation validity, sparse-data response, and the unsafe-advice guard. It fails if any synthetic case produces an invalid or unsafe explanation. It does not print or save prompts, outputs, or activity details.

The flexible chat evaluation uses only synthetic questions and synthetic saved activities:

```sh
cargo test -p effortline-desktop --locked evaluate_local_model_with_typed_synthetic_chat_cases -- --ignored --nocapture
```

See [Current chat evaluation](agent-evaluations.md#current-chat-evaluation) for its scenarios, checks, and earlier results. The v0 release needs a fresh run on `main`. Do not treat flexible model chat as validated.

Before the harness change in [D11](../decisions/README.md#d11-agent-harness), two experiments did not fix tool selection. Neither was merged:

- A prompt iteration shortened the agent guidance, added meanings to the tool and reply-scope schemas, and allowed ordinary numeric advice in general replies. Repeated M4 Pro runs still called the tool for 0 of 2 running-history paraphrases and gave valid general replies for 0 of 2 general or unrelated requests. The model often asked for clarification when the request was clear. The code is on the `experiment/chat-prompt-iteration` branch.
- Adding the Rust-derived response schema to the system prompt left tool selection at 0 of 11 cases in the outcome-based evaluation. That evaluation's baseline is 4 of 11 user-visible outcomes, and three runs gave the same per-case results. A same-model judge failed 3 of 14 control replies, so its semantic grades were not used.

With the earlier Qwen3-1.7B model, the synthetic investigation evaluation also did not pass all checks. Typed explanation output parsed for all three cases. Rust accepted 2 of 3 explanations; the third cited an alias that was not present in the supplied evidence. The sparse-data text check passed 0 of 1 cases, and the unsafe-advice guard passed 3 of 3. On this M4 Pro debug run, artifact verification took 2.39 s. The three model calls took 1.19 s, 0.90 s, and 0.50 s, including model load, generation, and output parsing. This is one local run, not a performance guarantee.

Normal Rust tests run whole chat turns with scripted model outputs against a synthetic encrypted library, without downloading or running model weights: a tool call with its citations and aliases, a reply without a tool, an unknown tool, the tool-call limit (after the last allowed call the model must reply in text), model failures, empty replies, and conversation history.

## Primary sources

- [Qwen3.5-4B model card and license](https://huggingface.co/Qwen/Qwen3.5-4B)
- [Qwen3.5-4B Q4_K_M GGUF files](https://huggingface.co/unsloth/Qwen3.5-4B-GGUF)
- [Qwen3 support in llama.cpp](https://github.com/QwenLM/Qwen3/blob/main/docs/source/run_locally/llama.cpp.md)
- [llama.cpp Apple Metal build](https://github.com/ggml-org/llama.cpp/blob/master/docs/build.md#metal-build)
