# Prompt writing

Read the product architecture and the manual for the model feature before you edit a prompt. For Effortline's local chat, start with [the local-model guide](local-model.md).

## Find the cause first

Do not change prompt text just because a reply or evaluation failed. Check the model request, tool schema and description, tool result, parser, and evaluation first. Fix code or missing data in its owning layer. Put required behavior such as allowed tools, valid IDs, limits, and permissions in typed code and schemas. Use prompt text for judgment and wording that code cannot enforce.

Follow the agent guidance published by the model labs, not habits that work against it ([D11](../decisions/README.md#d11-agent-harness)). Shape the agent mainly with a short system prompt and clear tool descriptions, and check it with evaluations. Describe each tool as you would to a new teammate: what it does, when to use it, what it returns, and what it cannot do. Use code limits where that guidance calls for them, such as permissions, data access, and risky actions; do not add code rules as a reflex to patch the model's wording. Keep the prompt free of rules that conflict.

Add prompt text only when a repeatable failure shows that the model needs guidance. First remove or revise a rule that already covers the behavior. Keep each rule in one place. Do not add text to work around a bug, an evaluation problem, a provider setting, or an open product decision.

## Remove structure the model no longer needs

Harness structure has a goldilocks zone, and it moves as models improve. A rule that patched a gap in an older model becomes cost without benefit in a newer one. Re-audit prompts and harness rules when the model changes, and remove what no longer earns its place. Measure the change with evaluations before and after, and compare score and cost, not score alone.

Avoid these patterns unless an evaluation on the current model shows they help:

- **Verification rituals.** Telling the model to double-check its work, or to look something up again after it already did. Check finished work once against clear completion criteria instead.
- **Redundant review.** A reviewer that checks every tool call or intermediate step. Review the finished result, not each step.
- **Reasoning scaffolds.** Tags or tools that tell the model to think out loud, when the model already reasons between tool calls.
- **Fixed process guidance.** Prescribing the steps to a task. Give the goal, the reasons behind it, and the completion criteria. Prescribe steps only when their order or completeness matters.
- **Narrow, overlapping tools.** Prefer a few broad tools with simple interfaces. Keep a narrow tool only when it enforces a boundary or testing shows it helps.
- **Mandatory delegation.** Offer a specialist or a tool, do not require the model to use it. Let the model divide work by the context each part needs.
- **Boosters.** IMPORTANT, MUST, CRITICAL, or "be extra careful" add effort without a calibrated signal. Use a real effort control instead, or state the completion criterion.
- **Hidden resource signals.** When a limit bounds the model's work, show it the limit. A budget too small for the task makes the model stop early.

For each rule kept, say when it applies and why.

This guidance comes from frontier-model labs. Effortline's local model is smaller, so a pattern that is dead weight on a frontier model may still be load-bearing here. Do not remove a rule on the article's say-so. Remove it only when the local evaluation shows no loss.

Source: Anthropic, "Unhobbling agent harnesses", https://claude.dev/blog/unhobbling-agent-harnesses/, 2026-12-08.

## Write for people

Prompts and tool context can appear in model replies. Use clear words that are safe to show to users. Name tools and fields for their meaning. Explain internal terms when they cannot be avoided. Write short, direct instructions that describe the result you want and how to recognize it. Avoid repeated rules, slogans, and examples unless an evaluation shows they improve the result.

State the reply format in the instruction. Do not rely on headings, tags, or formatting alone to control the answer. Mark user text and tool results as data, not instructions. Check the full request for conflicting rules, including examples and conditional context.

## Keep prompt text in its source file

Store prompt wording in the owning Markdown file, not in orchestration code. Keep fixed guidance separate from context added for a specific turn. Put changing user or tool data after the conversation history when possible. Do not copy code-owned facts such as tool names, enum values, or limits into prose; pass them through typed results or schemas.

## Check the change

Review the full prompt the model receives, not only the edited file. Run the affected synthetic evaluations with the production model and settings. Check nearby scenarios too, and repeat runs when model output can vary. Report the result and remaining risk in the PR. Keep prompts, model output, and private user data out of diagnostics.

Use [Agent behavior evaluations](agent-evaluations.md) to define scenarios, separate deterministic and semantic checks, calibrate judges, and interpret small samples.
