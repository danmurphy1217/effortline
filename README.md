# Effortline

Effortline is a free, local-first desktop companion for endurance athletes. You ask about your own training in plain language. Code calculates the numbers and links each measured claim to source activities. Chat uses a free local model, or a remote model with your own API key. There is no feed, account, or subscription. Do not put personal activity files in this repository.

The direction is in the [product vision](docs/product/vision.md), the order of work is in the [roadmap](docs/product/roadmap.md), and product decisions are in the [decision log](docs/decisions/README.md).

## Current state

Effortline has no tester release yet. On `main`, the desktop app can:

- Unlock with Touch ID or your Mac password when the app opens (D12).
- Answer with the free model on your Mac, or opt in to OpenAI or Anthropic with your own API key (D13). The local model (about 2.7 GB) downloads only after you ask, and the app verifies it. It answers fast or thinks first.
- Import FIT files from any sport into an encrypted local library, up to 32 at once, or a whole Garmin or COROS export as a zip archive or folder. The library key stays in the macOS Keychain.
- Connect Garmin Connect and COROS once. The app syncs new activities at launch, every hour while it is open, and on request, and it shows each sync problem (D14).
- Chat about health and training. The model reads the saved activities of any sport through Rust tools. Rust calculates every number and cites the source activities. Missing data stays missing. One line under the chat box says the guidance is not medical advice (D3). The chat is saved in the encrypted library and continues across launches (D15).
- From the **More** menu: get help by email, see the licenses, and delete everything. Delete everything keeps the local model file and the diagnostic logs.

Known limits:

- Measured answers are reachable only through chat, and chat needs the local model or the athlete's own API key.
- A synthetic evaluation grades chat replies against each synthetic athlete's database ([agent evaluations](docs/engineering/agent-evaluations.md)). The v0 release needs a fresh run on `main`.
- FIT tests use synthetic files. Broad Garmin or COROS compatibility is not established. The tools do not yet expose cadence or power.
- Library browsing, saved answers, backup and restore, and export are not available yet.
- The first tester release, v0 ([D16](docs/decisions/README.md#d16-v0-release-scope)), still needs a minimal athlete memory ([D17](docs/decisions/README.md#d17-athlete-memory)), real-world metric verification ([D18](docs/decisions/README.md#d18-real-world-metric-verification)), docs that agree with the code, a fresh chat evaluation against the quality floor in [D14](docs/decisions/README.md#d14-first-tester-build), a verified release build, a privacy audit, and a test on a clean Mac.

## v0

v0 is the first tester release ([D16](docs/decisions/README.md#d16-v0-release-scope)): an Apple Silicon macOS app. You add activities from any sport and ask any question in chat. There is no list of supported questions. The model answers through typed Rust tools over your data. Rust calculates every number, and each measured claim cites its source. The agent can coach you, with a clear statement that Effortline takes no liability for its guidance. Before release, v0 adds a short athlete memory that you can view, edit, and clear.

## v1 and later

You will be able to browse your library, save answers, back up and restore your library with a password, and export any of your data. Effortline stays free; a "buy me a coffee" link will accept donations. Windows and Linux packaging will come later; the core and backup format must stay portable. The [roadmap](docs/product/roadmap.md) tracks the status and order of this work.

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

`cargo test -p effortline-core` runs the core FIT importer and encrypted storage tests. These synthetic tests do not establish broad Garmin or COROS compatibility. Saving the same file again does not create a duplicate.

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
- [Product vision](docs/product/vision.md) and [roadmap](docs/product/roadmap.md): direction and milestones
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
