# Effortline

Effortline is a free, local-first desktop companion for endurance athletes. You ask about your own training in plain language. Code calculates the numbers and links each measured claim to source activities. Chat needs an optional local model that you download once. There is no feed, account, subscription, or remote inference service. Do not put personal activity files in this repository.

The direction is in the [product vision](docs/product/vision.md), the order of work is in the [roadmap](docs/product/roadmap.md), and product decisions are in the [decision log](docs/decisions/README.md).

## Current state

Effortline has no tester release yet. On `main`, the desktop app can:

- Unlock with Touch ID or your Mac password when the app opens (D12).
- Answer with the free model on your Mac, or opt in to OpenAI with your own API key under **Model** (D13).
- Open on one chat screen. **Add FIT files** imports up to 32 files at once into an encrypted local library; the key stays in the macOS Keychain.
- Download the local model (about 2.7 GB) after the user asks, and verify it. Chat runs on this Mac, fast or thinking first.
- Chat about health and training. The model reads the saved activities of any sport through Rust tools: find activities, read one, summarize recent training, and compute measures and comparisons. Rust calculates every number and cites the source activities. Missing data stays missing. One line under the chat box says the guidance is not medical advice.

Known limits:

- Measured answers are reachable only through chat, and chat needs the local model or the athlete's own API key.
- On the synthetic evaluation, which grades replies against each athlete's database with a calibrated judge, the local model passes 26 of 38 M1 scenarios in its fast mode and 30 of 38 when it thinks first; GPT-6.1 Terra, with the athlete's own key, passes 110 of 114 runs over three runs ([D10](docs/decisions/README.md#d10-evaluation-grading), [D11](docs/decisions/README.md#d11-agent-harness), [D13](docs/decisions/README.md#d13-optional-remote-model-with-the-athletes-own-key)).
- FIT tests use synthetic files. Broad Garmin or COROS compatibility is not established. The tools do not yet expose the recording device, cadence, or power.
- Library browsing, saved answers, backup and restore, export, and deletion are not available.
- The no-liability line under the chat box still needs the founder's review before testers use the app (D3, D14).
- The first tester build is defined in [D14](docs/decisions/README.md#d14-first-tester-build); it is not built yet.

## First product slice

M1 is an Apple Silicon macOS app for early testers. You import FIT files from any sport and ask any question in chat. There is no list of supported questions. The local model answers through a small set of typed tools over your data. Rust calculates every number, and each measured claim cites its source. The agent can coach you, with a clear statement that Effortline takes no liability for its guidance. You can browse your library, save answers, back up and restore your library with a password, and export or delete any of your data. Effortline stays free; a "buy me a coffee" link accepts donations. Windows and Linux packaging will come later; the core and backup format must stay portable. The [roadmap](docs/product/roadmap.md) tracks M1 status and its exit gate.

## Develop

Install [Rust](https://rust-lang.org/tools/install/), [pnpm](https://pnpm.io/installation), and the [Tauri macOS prerequisites](https://v2.tauri.app/start/prerequisites/). Run the setup script to fetch the locked Rust and desktop dependencies:

```sh
./scripts/setup-dev.sh
```

Then run:

```sh
cargo test -p effortline-core
pnpm --dir apps/desktop check
pnpm --dir apps/desktop tauri dev
```

`cargo test -p effortline-core` runs the core FIT importer and encrypted storage tests. These synthetic tests do not establish broad Garmin or COROS compatibility. The save command uses the exact bytes held by the preview. Saving the same file again does not create a duplicate.

Before a code change, run the relevant checks:

```sh
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
pnpm --dir apps/desktop test
pnpm --dir apps/desktop check
pnpm --dir apps/desktop lint
pnpm --dir apps/desktop format:check
pnpm --dir apps/desktop build
```

## Documentation

- [Agent instructions](AGENTS.md): rules for every change and the order of precedence between documents
- [Product vision](docs/product/vision.md) and [roadmap](docs/product/roadmap.md): direction, milestones, exit gates, and the next slice
- [Decision log](docs/decisions/README.md): approved product decisions
- [Architecture and product boundaries](docs/engineering/architecture.md)
- [Code guidelines](docs/engineering/code-guidelines.md)
- [Testing strategy](docs/engineering/testing.md) and [agent evaluations](docs/engineering/agent-evaluations.md)
- [How to make a safe change](docs/engineering/delivery.md)
- [Local model](docs/engineering/local-model.md) and [prompt writing](docs/engineering/prompt-writing.md)

Effortline is licensed under [GNU GPLv3](LICENSE). Contributions must keep private data, secrets, and personal exports out of the repository.

## Local diagnostic logs

Effortline keeps diagnostic logs on your device to help investigate errors and slow saves. On macOS, open `~/Library/Logs/com.danmurphy.effortline/` in Finder using **Go → Go to Folder**. The files are `diagnostics.jsonl` and `diagnostics.previous.jsonl`, each limited to 1 MiB.

Logs include app version, platform, event times, operation IDs, save-stage timings, sample counts, and error codes. They do not contain activity contents, filenames, routes, or keys. Nothing is uploaded. Review logs before you choose to share them. To clear them, quit Effortline and delete only those two diagnostic files. This does not remove library data. Logs are best effort and may omit records if the disk is unavailable or the app stops suddenly.

The preview checks whether the file is already saved. Existing files show **Already in your library** without a Save button. This check may ask for Keychain access. After the first successful library check or save, the library stays unlocked in memory until the app quits or a storage operation fails. Later saves reuse that session. Fully quit the app before testing a Keychain permission change.
