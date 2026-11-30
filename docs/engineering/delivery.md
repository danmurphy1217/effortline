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

**Audit for the chat MVP (2026-11-12):** the paths the app's single screen can reach (batch import and chat) log fixed stage names, counts, durations, statuses, and error codes; no file names, paths, activity contents, prompts, or model output. Logs stay on the device in two rotating files of up to 1 MiB, mode 0600 in a 0700 directory, and a disk error stops logging without failing the app. The single-file save events (`SaveFinished`, `LibraryCheckFinished`) record full results; the UI no longer reaches them, and they go with the follow-up that removes those commands. Users cannot yet view the logs from the app.

**Audit of the code for the first tester build (2026-11-30):** every diagnostic field is a fixed string, a closed enum, a number, or a bool, so no path, login, prompt, model output, or provider text can reach a log. Garmin and COROS sync, export import, Delete everything, Get help, remote models, chat compaction, and the app lock write no diagnostics. Errors become closed codes before the UI or a log sees them. The app contacts no host at launch unless a service is connected; it has no telemetry, updater, crash reporter, or web fonts. The Get help draft holds the app and macOS versions and each service's last sync result, never a login, email address, or activity. This audit led to these fixes: COROS requests are HTTPS only, including the download link COROS returns; a Garmin sync's unencrypted downloads are removed at launch after a crash and by Delete everything; Delete everything also removes the diagnostic logs; the hourly sync and Get help read no login while the app is locked; and a remote model's error keeps no provider text. Still to do: audit the log files that a test session on the release build writes.

## macOS release build

Testers get a signed and notarized Apple Silicon disk image, so it opens without a Gatekeeper warning. `scripts/release-macos.sh` regenerates the license notices the app shows (D4), builds it, checks the signature, notarizes and staples the app and the disk image, and confirms that macOS accepts both. The maintainer's account holds the credentials; they never enter the repository.

One-time setup:

1. Join the Apple Developer Program.
2. In Xcode, open Settings → Accounts → Manage Certificates and add a **Developer ID Application** certificate. An "Apple Development" certificate only signs development builds.
3. For notarization, create an App Store Connect API key with the Developer role and download its `.p8` file, or create an app-specific password for your Apple ID.

Each release:

```sh
export APPLE_SIGNING_IDENTITY="Developer ID Application: <name> (<team id>)"
export APPLE_API_ISSUER=<issuer id> APPLE_API_KEY=<key id> APPLE_API_KEY_PATH=<path to .p8>
# or: export APPLE_ID=<apple id> APPLE_PASSWORD=<app-specific password> APPLE_TEAM_ID=<team id>
scripts/release-macos.sh
```

The script refuses to run with a development certificate or missing notarization credentials. The pre-release gate above still applies.

### App icon

The icon's source is `apps/desktop/src-tauri/icons/app-icon.svg`: a white script E, centered on its bounds, on a dark tile in the macOS icon grid. After a change to it, regenerate the icon set, then delete the `android` and `ios` folders that the command also writes, since the app ships for macOS only:

```sh
pnpm --dir apps/desktop tauri icon src-tauri/icons/app-icon.svg
```

### Development builds

Cargo runs binaries through `scripts/dev-run.sh` on Apple Silicon (`.cargo/config.toml`). It signs the development desktop app with the first Apple Development identity in your keychain, so a Keychain **Always Allow** lasts across rebuilds; an ad-hoc signature changes with every build, and macOS then asks again. Tests and other binaries run unchanged. Set `EFFORTLINE_DEV_SIGNING_IDENTITY` to choose an identity, or to `-` to skip signing.

## Verification

For the current foundation, run the commands in [Testing strategy](testing.md). When CI does not run, the local checks are the only verification, so list them in the PR. A product feature is not complete because the scaffold builds. Its own behavior, failure path, and user message must pass the relevant checks.

## Troubleshooting

- If Rust is missing, install it from the [official Rust installer](https://rust-lang.org/tools/install/) and reopen the shell.
- If the desktop build fails before app code runs, check the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/) for that OS.
- If a private file appears in `git status`, remove it from the staging area and keep it outside the repository. Do not weaken the ignore rules to make the commit easier.

## Related

- [Architecture and product boundaries](architecture.md)
- [Code guidelines](code-guidelines.md)
- [Testing strategy](testing.md)
- [Project status and setup](../../README.md)
