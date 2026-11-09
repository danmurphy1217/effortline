# How to make a safe change

This guide keeps a small change complete without adding work that the product does not need.

## Steps

1. Read [agent instructions](../../AGENTS.md), the [roadmap](../product/roadmap.md), the [architecture](architecture.md), and the [code guidelines](code-guidelines.md). Confirm that the change belongs to an approved slice. Identify the owner of the behavior you will change.
2. Inspect the current code and tests. State the user-visible result, failure path, and any contract or migration that changes. For a roadmap slice, write a short plan first: domain contracts, evidence, privacy, migration and rollback, tests and evaluations, and the docs you will touch.
3. Edit the owning module. Keep inputs typed and validate them at the boundary. Preserve original source data and stable error codes.
4. Add only tests for consequential behavior that no stronger existing test protects. Cover the happy path and each sparse, corrupt, permission-denied, and retry case that applies. Use real storage for durability paths and real recorded provider exchanges only when a provider adapter exists.
5. Run the focused checks, then review the full diff. Scan for credentials, private FIT files, personal data, unsafe logs, and unplanned network access. Do not commit a private fixture to make a test pass.
6. Update the affected docs, the roadmap status, and the evaluation status in the same PR. Mark a capability shipped in the PR that delivers it only when its checks pass. The label takes effect when the PR merges.
7. Commit and push only intentional files. Fix a failing check; do not skip it to make CI green. CI runs once for each change to a pull request that is ready for review, and for each push to `main`. Draft pull requests skip CI; marking one ready for review runs it. CI macOS and Windows minutes are limited on this private repository, so run the local checks first and push batched commits at milestones, not after every small step.
8. End the PR description with the user-visible outcome, the checks that ran and any that could not run, remaining risks, open decisions, and the next unblocked slice.

## Pre-release gate

Before any tester release, audit the on-device diagnostic logs and traces so that support can investigate failures without data leaving the device. Keep diagnostics bounded and structured. Exclude activity contents, routes, notes, credentials, raw prompts, model outputs, and full file paths. Verify the safe fields, retention, deletion, and failure behavior. If users can export diagnostics, make export explicit and let them inspect the bundle before they share it. Do not release until the privacy audit and its tests pass.

## Verification

For the current foundation, run the commands in [Testing strategy](testing.md). The founder does not pay for GitHub Actions: the account has a $0 Actions budget. When the monthly included minutes run out, CI jobs do not start until the quota resets, and GitHub marks them failed. Until then, the local checks are the only verification, so list them in the PR. A product feature is not complete because the scaffold builds. Its own behavior, failure path, and user message must pass the relevant checks.

## Troubleshooting

- If Rust is missing, install it from the [official Rust installer](https://rust-lang.org/tools/install/) and reopen the shell.
- If the desktop build fails before app code runs, check the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for that OS.
- If a private file appears in `git status`, remove it from the staging area and keep it outside the repository. Do not weaken the ignore rules to make the commit easier.

## Related

- [Architecture and product boundaries](architecture.md)
- [Code guidelines](code-guidelines.md)
- [Testing strategy](testing.md)
- [Project status and setup](../../README.md)
