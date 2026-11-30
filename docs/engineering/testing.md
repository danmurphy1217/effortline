# Testing strategy

A test earns its place when it catches a plausible, consequential failure that existing checks do not cover. Coverage is a signal, not a quota. Test behavior and durable state, not private call order or a library's own implementation.

## Test at the owning boundary

- Use unit tests for FIT field parsing, identity, matching, units, calculations, tool validation, and error mapping.
- Use integration tests with real SQLCipher and encrypted files for commit, crash recovery, migration, save/reopen, and backup/restore. Do not mock the storage engine for those contracts.
- Use a few end-to-end runs for the full signed-app journey. Do not repeat every business case at every layer.
- Keep model evaluations small and varied. Score numerical claims, evidence IDs, insufficient-data responses, unsafe coaching, and injected instructions separately. A plausible story with wrong evidence fails.
- Label synthetic corruption, disk-full, model-crash, and provider-error fixtures as synthetic.

For model behavior evaluation, follow [Agent behavior evaluations](agent-evaluations.md). Report each scenario and run count; a small synthetic sample is a smoke check, not a reliability estimate.

Provider calls (Garmin Connect, COROS, OpenAI, and Anthropic) have no recorded cassettes yet. When you add them, record a small set of real request/response exchanges for distinct contract assumptions. Remove secrets and personal data, inspect each recording, replay it offline in CI, and keep opt-in live checks for current compatibility. Never fabricate a cassette or treat a replay as proof that the provider still works today.

## Current checks

```sh
cargo test --workspace --locked
cargo fmt --all --check
cargo clippy -p effortline-core --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --locked -- -D warnings
pnpm --dir apps/desktop test
pnpm --dir apps/desktop check
pnpm --dir apps/desktop lint
pnpm --dir apps/desktop format:check
pnpm --dir apps/desktop build
```

The core crate has synthetic FIT importer tests for valid data, missing fields, and bad input. These tests do not establish broad Garmin or COROS compatibility. Storage tests use real SQLCipher and synthetic FIT bytes. They cover save/reopen, duplicate imports, wrong keys, concurrent opens, damaged or missing originals, cleanup of uncommitted files, the canonical sport mapping, stored altitude, the version-1 upgrade, including an upgrade that fails partway, rolls back, and succeeds on the next open, the version-5 upgrade, which maps each saved sport again from its stored FIT codes, and athlete memory: revision-checked saves, all-or-none line edits that leave other lines untouched, clearing, the skip after three failed updates, and the version-6 upgrade; and elevation gain, which is the device's total ascent when the file has one and otherwise counts only climbs of more than 3 m, with the version-7 upgrade that reads total ascent from the originals. Toolset tests cover filters, limits, downsampling, every measure with missing data and citations, and a pin of every measure to the analysis version. These tests simulate interrupted writes; they do not prove power-loss recovery. Desktop tests cover cancellation, secret-access failure, safe error responses, exact-byte saves after a source file changes, and duplicate retries.

The live Keychain test is excluded from normal CI. Run it on a development Mac:

```sh
cargo test -p effortline-desktop --lib --locked library_save::tests::live_keychain_preview_save_reopen_and_missing_key -- --ignored --exact
```

This test creates a disposable Keychain entry, saves synthetic FIT bytes through the desktop save handler, reopens the encrypted library, and checks that a missing key is not replaced. It deletes its test entry when it ends. It does not access the app's real library key.

Keychain-backed native checks must use a consistently signed app. `tauri dev` and the default debug bundle can be ad-hoc signed; macOS may deny their access to a Keychain item created by the signed app. Build a local Apple Development-signed app with:

```sh
APPLE_SIGNING_IDENTITY="Apple Development: …" pnpm --dir apps/desktop tauri:build:signed
```

Open `target/debug/bundle/macos/Effortline.app`. Do not use `tauri dev` to test the real library Keychain entry. The signing script clears macOS provenance attributes from the generated app bundle, signs it with the stable Effortline bundle identifier, and verifies the signature. This is a local development build, not a distribution or notarization workflow.

Before a tester build, check the native picker, cancel, save, duplicate save after restart, denied Keychain access, and error messages in the signed app. Unit tests simulate denied secret access; they do not prove the native permission prompt flow.

## Real-file check

Synthetic tests do not prove that real watches' files import. The real-file check runs a developer's own files through the canonical importer and the encrypted library, outside Git:

```sh
cargo run -p effortline-core --release --example real_file_check -- <zip archive, folder, or FIT file>...
```

It takes Garmin or COROS bulk exports, folders of FIT files, and single FIT files, and imports every file into one temporary library with a random key, which it deletes at the end. It then reads the library back and prints Markdown tables: activities by sport and device, with how many have distance, timer time, heart rate, and altitude; files not saved, by error code; and the raw FIT codes of sports outside the canonical list. The output has counts, sports, device numbers, and error codes only, never file names, dates, or activity values, so it can go into this guide. Turn each problem it finds into a synthetic fixture and a test before you fix it. Do not commit the files themselves.

**First run (2026-11-30):** a COROS bulk export, three Garmin Connect activity downloads (one an indoor ride), two single COROS files from hikes, and loose copies of three of those files. Every file imported, and every repeat was found, across zip archives, a folder, and single files. Distance, timer time, heart rate, and altitude are present in each outdoor run and hike.

| Sport as imported | Devices | Result |
| --- | --- | --- |
| Running | COROS product 824 and 833, Garmin product 4532 | Imported, with all four kinds of data |
| Hiking | COROS product 824 | Imported, with all four kinds of data |
| Cycling (indoor) | Garmin product 4532 | Imported, with distance, timer time, and heart rate; no altitude, as expected indoors |
| Strength training (FIT sport 10, sub-sport 20) | COROS product 824 and 833 | Imported, with timer time and heart rate; no distance or altitude, as expected |

One hike was recorded in the watch's trail-run mode (FIT sport 1, sub-sport 3), so it imports as running, as the file says. Not covered yet: outdoor cycling, swimming, and other devices.

### Metric verification

Import is not enough: v0 must show that Effortline's values are right ([D18](../decisions/README.md#d18-real-world-metric-verification)). The metric check imports the same inputs as the real-file check, then compares each activity's values in Effortline with the file's own session, lap, activity, and file ID values:

```sh
cargo run -p effortline-core --release --example metric_check -- <zip archive, folder, or FIT file>...
```

| Metric | Compared with | Bands |
| --- | --- | --- |
| Distance | The sum of the laps | ≤ 0.1%, ≤ 1%, > 1% |
| Timer time and elapsed time | Session timer time and elapsed time | ≤ 1 s, ≤ 5 s, > 5 s |
| Average pace | The session's average speed | ≤ 1, ≤ 5, > 5 s per km |
| Heart rate (Effortline's median) | The session's average heart rate | ≤ 1, ≤ 3, > 3 bpm |
| Elevation gain | The session's total ascent | ≤ 2 m or 2%, ≤ 10%, > 10% over or under |
| Sport | The session's sport and sub-sport | A table of each pair and Effortline's sport |
| Date | The recorder's local date against this Mac's time zone | Same or different |
| Duplicates | The same device, serial number, and creation time with different bytes, and overlapping activities from two devices | Counts, and which import paths delivered the same bytes |

It prints counts only, never values, dates, offsets, hashes, or file names. Provider-displayed values are compared by hand for a few activities, because they are not in the files.

**First run (2026-11-30),** on the files of the real-file check:

- Timer time, elapsed time, distance against the laps, and pace are within the tightest or middle band on every activity.
- Heart rate: Effortline's median is within 3 bpm of the file's average on every activity.
- Sport and sub-sport map as intended: trail and indoor runs are running, and strength training is its own sport.
- No recording arrived twice with different bytes. The same bytes through two import paths were saved once.
- **Defect:** elevation gain is more than 10% above the file's total ascent on most outdoor runs. Effortline adds every rise between altitude samples, with no smoothing.
- **Difference:** on a few activities, the date in this Mac's time zone differs from the date where the activity was recorded. Effortline shows dates in the Mac's time zone.
- Not covered yet: outdoor cycling, swimming, a Garmin bulk export, and files that arrived by Garmin or COROS sync.

## Manual import and chat check

Run these steps in the signed app. Fully quit the app before a Keychain **Deny** test: after the first library save or check, the library stays unlocked in memory until the app quits or a storage operation fails.

1. Open the app. The lock screen should open the Touch ID sheet. Cancel it; the app stays locked and offers **Unlock**. Unlock with Touch ID or the Mac password.
2. Open **Sources**, select **Add files** beside **FIT files, any device**, and choose FIT files kept outside the repository. If Keychain asks, select **Deny** and confirm the import reports a key-access error. Try again and allow access; confirm the summary line counts the added activities.
3. Quit and reopen the app; unlock again. Add the same files again; confirm they are reported as already saved, with no duplicates.
4. Cancel the picker, and try an invalid FIT file. Neither should add an activity.
5. Open the model picker under the message box and choose an OpenAI model. Paste an OpenAI API key and select **Save key**. A wrong key should say that the provider did not accept it. With a real key, ask a question and confirm the reply. Then choose **Qwen3.5 4B** under **On this Mac**, select **Remove key**, and confirm the chat uses the local model again.
6. Install the model if needed, then ask "How was my training this week?" and "Tell me about my latest run." Confirm both replies use the saved activities, the second without a follow-up question, and that each reply appears as it is written.

Native checks leave synthetic activities in the app library at `~/Library/Application Support/com.danmurphy.effortline/library/`, outside Git. Do not delete an object file, database row, or Keychain entry by hand. To remove them, use **Delete everything** in the **More** menu; it also removes the Garmin and COROS logins and the API keys.

## Storage timing checks

Two synthetic tests report save-stage timings with real SQLCipher and file storage in a temporary directory. They use an in-memory test secret, so they do not measure Keychain access, and they have no wall-clock pass or fail threshold:

```sh
cargo test -p effortline-core --locked synthetic_save_stage_timings -- --ignored --nocapture
cargo test -p effortline-core --locked synthetic_large_save_stage_timings -- --nocapture
```

The second test saves a 16,705-sample FIT, then a distinct 16,706-sample FIT, into a temporary library that already holds 64 synthetic activities. Timings are diagnostic, not performance guarantees.

## Related

- [Agent behavior evaluations](agent-evaluations.md)
- [Architecture and product boundaries](architecture.md)
- [How to make a safe change](delivery.md)
- [Project status and setup](../../README.md)
