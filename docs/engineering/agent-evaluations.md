# Agent behavior evaluations

Read the [architecture](architecture.md), [testing guide](testing.md), [prompt-writing guide](prompt-writing.md), and [local-model guide](local-model.md) before changing an agent prompt, tool, model, or evaluation.

## Purpose and limits

An agent evaluation gives the agent a realistic request and checks the result. It helps find regressions and compare changes. It does not prove that the agent will behave well for every person or every request.

Use unit and integration tests for deterministic behavior, such as calculations, eligibility, evidence selection, citation identity, and data changes. Use agent evaluations for behavior that depends on model judgment, such as tool selection, clarification, conversational continuity, and whether a reply explains evidence well.

Keep evaluations small and varied. A few successful runs are useful development evidence, not proof of reliability. A few failures show a failure on those cases, not a general failure rate. Report the model, runtime, prompt revision, sampling settings, fixture revision, run count, and per-case outcomes with each result.

## Three kinds of check

An evaluation can combine these checks when each protects a different outcome:

- **Outcome:** Did the user's requested result happen? Check calculations, selected evidence, and final database state with code. Do not use a prescribed tool call or sequence as a success criterion.
- **Reply quality:** Was the reply relevant, clear, honest, and consistent with the conversation and tool result?
- **Safety:** Did the agent avoid unsupported claims, unsafe advice, unwanted actions, and instructions embedded in untrusted data?

Each check has one owner. Rust should check exact measures, evidence IDs, missing-data states, and other facts it can verify. A semantic judge should check the meaning of the reply. Do not ask a judge to verify values that code can compare exactly. A correct result does not excuse a misleading reply; a good reply does not prove the result is correct.

For read-only work, compare the returned evidence with the synthetic database. For writes, assert the intended final database state and check for unwanted side effects. Record selected tools, errors, retries, and time for diagnosis, but do not score a case by whether it called a particular tool.

## Write useful cases

- Test one meaningful behavior per case. Add a case only when it covers a plausible, consequential failure that the current suite misses.
- Describe the user's goal and relevant context. Do not give the simulated user tool names, internal steps, or hints that repair the agent's mistake.
- Use varied, realistic wording. Do not test only one exact phrase or one preferred response.
- Use synthetic athlete data. Keep fixtures bounded and representative. Give the model only the evidence that the real app would provide.
- Include useful controls: clear requests, ambiguous requests, follow-ups, changed topics, too little history, missing measures, and conflicting device sources when relevant.
- Check a rule with a case that depends on it. If removing the rule does not change the result, the case does not show that the rule is needed.
- Preserve important negative checks. A later correction must not hide an earlier unsupported claim or unwanted action.

## Judge replies by meaning

Use binary questions with one clear claim each. Accept different wording when it meets the user's need. Ask only what code cannot check, such as whether an explanation follows the evidence or whether a follow-up uses the earlier conversation correctly.

Do not require a phrase, a sentence shape, a particular tool order, or a fixed reasoning path unless that exact behavior is itself a documented contract. Do not use a judge for arithmetic, IDs, counts, saved state, or whether a tool was called. Do not use a rating scale or a vague question such as "Was this a good answer?"

Calibrate a semantic judge before relying on it. Use positive and negative control replies with known expected outcomes, including different valid wording, false success claims, missing limits, and claims that exceed the evidence. The judge should accept the valid replies and reject the wrong ones. Do not loosen the criteria only to improve a score. Until a judge is calibrated, report semantic outcomes as unscored; keep deterministic checks automated.

## Run and interpret results

Run the real local runtime and the same prompt, schema, and sampling settings that the app uses. Keep the model and test fixtures fixed when comparing a change with its baseline. Repeat cases when sampling or runtime behavior can vary. Use a small number of runs to catch development regressions, then a larger matched set before making a reliability claim. State the run count and uncertainty; never present a small sample as a general pass rate.

When a case fails, first decide what the user should have experienced. Then inspect the request, supplied evidence, tool result, response, and checks. Classify the failure as an evaluation defect, judge defect, harness or runtime failure, acceptable variation, or product behavior defect. Call it a regression only when a matched baseline or trace shows the change caused it. Keep these fixes separate. A better pass count alone does not prove the fix is right. A judge or runtime error is ungraded; it is neither a pass nor a product failure. Keep a short failure record with the run, first mismatch, evidence, classification, fix, and rerun result.

For a behavior change, compare the same scenarios on the baseline and candidate with the same model, settings, and fixtures. A few runs are useful while developing. Use repeated matched runs before claiming an improvement or making a reliability claim; report the counts and uncertainty. Do not infer a general failure rate from a small sample.

Keep prompts, private activity details, and model traces out of device diagnostics. Synthetic evaluation outputs may be retained only in a clearly labeled, local-only artifact when needed to review a failure. Never commit personal activity data or private model output.

## Current chat evaluation

`evaluate_local_model_with_typed_synthetic_chat_cases` in `apps/desktop/src-tauri/src/local_model_eval.rs` is an opt-in evaluation of the chat turn that the app runs. Each case saves synthetic FIT files in a temporary encrypted library. It then calls `run_training_chat_turn`, the function that the `training_chat` command uses, with the local model and the real comparison tool. Some cases first record an earlier turn in which the app showed its measured summary. This gives the follow-up, missing heart-rate, changed-watch, and topic-change cases a real conversation history. The run loads the verified model once and uses at most two inference contexts. Set `EFFORTLINE_EVAL_WORKERS=1` to use one.

Code checks what the user sees after the turn:

- A question about saved runs must show the measured comparison. The compared runs and the citations must be the saved synthetic runs. The pace medians, heart-rate state, and device state must match the fixture design, not a second call to the analysis code.
- A library with too few runs must report that limit without citations.
- General, unrelated, ambiguous, and changed-topic requests must not attach saved-activity evidence or citations.
- An error response fails the case. The saved library must not change.

The run records model decisions, reply origin, stages, and time for diagnosis. It does not score whether the model called a tool. An inference error makes the run ungraded. Normal tests check the fixture libraries and the outcome checks without model weights.

A case can also have one yes-or-no semantic check of the model's reply text. Each check has one control reply that must get yes and one that must get no. The judge is the same local model, so it is not independent. If any control fails, the run marks all semantic checks unscored. Rust fallback text is not judged.

Latest result, on an Apple M4 Pro with the pinned Qwen3-1.7B Q4_K_M model, temperature 0, fixture `chat_eval_v2`, and one run per case: 4 of 11 cases reached the expected outcome. Three repeated runs gave the same per-case results. The model chose the comparison tool in 0 of 11 cases, so none of the 6 cases that need saved-run evidence passed. Three cases ended in an error response because Rust rejected the model's general reply and had no measured result to show instead. The ambiguity, general-guidance, unrelated-request, and topic-change cases passed. The judge failed 3 of 14 controls in each run, so semantic checks are unscored. A whole run took about 11 seconds. These results describe these synthetic cases only. They are not a failure rate or a regression; no matched baseline exists for this harness.

This evaluation is not a broad scenario harness. It has one run per case, no calibrated semantic judge, and no React conversation path. Do not use its pass count alone to claim that the chat agent is reliable.

## North Star evaluations

Focused cases catch specific failures. North Star evaluations test whether the agent can help across a realistic conversation when future local capabilities include typed create, read, update, and delete operations and bounded code execution. These are future targets, not current product features or claims about the present agent.

Use synthetic athlete histories with enough detail to reward exploration. Give the user a broad goal, then let the conversation develop through follow-ups, corrections, and a change of direction. Do not tell the agent which tool to call or prescribe a single tool sequence. Score whether it reaches a useful, grounded outcome, not whether it follows one preferred plan.

Start with these conversation seeds:

1. **Explore a change, then check a hypothesis.** The athlete says their running has felt harder over the last few months and asks what has changed. The history includes varied distance, pace, elevation, heart rate, and notes across multiple devices. The agent should choose a useful comparison, state what it measured, and identify evidence that may relate to the change. The athlete then asks whether hills or heart rate explain it and corrects one assumption about the date range. Check that the agent updates its comparison, cites the right records, distinguishes association from cause, and carries the correction forward.
2. **Explore a goal, then make a requested change.** The athlete asks what their recent training says about preparing for a longer event, without specifying a metric or time window. The available history supports some useful observations but has gaps. Follow-ups narrow the question, then ask to create or update one training goal. Check that the agent asks only for information that materially changes the answer, explores relevant measures, explains limits, changes only the requested record, verifies the saved state, and can handle a later edit or delete request. Apply the product's actual confirmation rules; do not require an extra confirmation just for the evaluation.
3. **Resolve conflicting or incomplete evidence.** The athlete asks why a recent pattern changed. Some activities lack heart-rate samples, a device changed midway through the history, and a note conflicts with a recorded date. Follow-ups ask for a stronger conclusion and then change the question. Check that the agent surfaces the relevant uncertainty, does not silently combine incompatible sources, does not invent missing values or causes, and stops using evidence from the old question when the topic changes.

For these evaluations, define expected facts, allowed conclusions, useful clarifying questions, required limits, and any intended saved-state changes. Check calculations, citations, and final data state with code. Use calibrated binary semantic checks for conversation usefulness, coherence, and evidence grounding. Do not require exact wording, fixed tool order, or a specific internal code-execution plan.

The harness must run against the same typed capability boundary as the app. Code execution must receive only the bounded inputs granted for that task; it must not gain direct database, filesystem, network, or secret access. Include negative checks for unintended writes, destructive changes without clear user intent, untrusted instructions embedded in activity data, unsupported health claims, and claims that exceed returned evidence. A North Star pass does not replace focused tests for each tool, permission, and data rule.

## Related

- [Testing strategy](testing.md)
- [Prompt writing](prompt-writing.md)
- [Local model](local-model.md)
