# Roadmap

This page says what Effortline does now, what is approved next, and what is only an idea. It has no dates, and plans can change as testers use the app. The choices behind it are in the [decision log](../decisions/README.md).

## v0: the first tester release

An Apple Silicon Mac app that answers questions about your own training from your own data, and that remembers who you are. [D16](../decisions/README.md#d16-v0-release-scope) sets its scope.

Built on `main`:

- Chat about health, exercise, and training, with a free model on your Mac or your own OpenAI or Anthropic key (D13). The chat is saved and continues across launches using `memlayers` three-layer memory: encrypted verbatim transcript (L2), bounded history search (`search_chat_history`, L1), and source-linked athlete facts plus pinned athlete edits via More > Memory (L0, schema version 8, D15, D17). The `memlayers` cutover closeout is complete on `main` (`#77`, `#78`, `#80`, `#81`, `#82`, plus CI caching in `#83`); the standalone public repository proposal is closed.
- Automatic background L0 memory updates with the athlete's opt-in remote model (D13); local model memory changes by hand while using live L1 search and L0 reads (D17).
- FIT import for every sport into an encrypted library, and zip or folder import of a Garmin or COROS export.
- Garmin Connect and COROS sign-in, with sync at launch, every hour while the app is open, and on request. The app shows each sync problem, and the chat knows when a source is out of date.
- Rust tools that calculate every number and cite the source activities.
- App lock with Touch ID or the Mac password (D12).
- Delete everything, the license list, and Get help by email.
- A developer check that imports real files and reports coverage by sport and device.

Left for v0, in order. Each step is one or more reviewable PRs.

1. **Docs and decisions.** The docs agree with the code, and D16 to D19 record the v0 direction.
2. **Athlete memory evaluations** ([D17](../decisions/README.md#d17-athlete-memory)): storage, migration, live three-layer chat cutover, Memory page, and remote automatic updates are built on `main`; remaining for v0 are the calibrated longitudinal scenario suite and long simulation.
3. **Real-world metric verification** ([D18](../decisions/README.md#d18-real-world-metric-verification)), beside step 2: compare Effortline's values with the files' own values, then fix each defect with a synthetic fixture.
4. **Release:** a fresh chat evaluation on `main` against the D14 quality floor, live OpenAI and Anthropic remote provider checks (`search_chat_history` and structured L0 updates with real keys), the privacy fixes, the signed and notarized release build and its log audit, and a test on a clean Mac.

## v1 and later

The order follows tester feedback.

- **Your data:** library browsing, saved answers, encrypted backup and restore with a password, export of any data, and a donation link.
- **Generated artifacts** ([D19](../decisions/README.md#d19-generated-artifacts)): charts, tables, reports, training plans, and dashboards that the app renders from typed specifications.
- **M2, goals and athlete context:** structured goals with dates and priorities, and records that keep what the athlete said apart from what the data shows. The athlete can edit, export, and delete each one.
- **M3, training decisions:** recommendations that account for goals and training load, as proposals with their reasons and evidence.
- **M4, planning in the app:** planned workouts that change only with the athlete's approval, with undo.
- **Windows and Linux:** the core and backup format stay portable for later adapters.

## Ideas, not commitments

Routes and coordination with other athletes stay hypotheses. Each would add a network data flow and needs its own decision under D1.
