# Decision log

These product decisions set Effortline's guarantees and scope. Each entry says what was decided. The maintainer keeps the full record, with its history and evidence, outside this repository. An approved decision overrides older text in other docs; update those docs in the same PR.

## D1. Local-first floor

Effortline always works offline, with no account. Athlete data leaves the Mac only through a feature that the athlete turns on and that says what it sends, such as a remote model with their own key (D13) or a Garmin or COROS connection (D14). Each new network data flow needs its own decision.

## D2. Every endurance athlete

Effortline serves any endurance athlete and sport with one small, sport-agnostic toolset. Adding a sport does not add tools. Import and analysis cover every sport in a FIT file.

## D3. Coaching and liability

The agent may coach fully, including training plans, with a clear statement that Effortline takes no liability for its guidance. Plans work back from the athlete's goal and its date. The agent mentions possible injuries or conditions only cautiously, and it tells the athlete to see a doctor, at once for urgent symptoms. Every number about the athlete's own data comes from a Rust tool. The line under the chat box reads: "General guidance, not medical advice; Effortline takes no liability for it. For pain or urgent symptoms, see a doctor."

## D4. Backup, export, and deletion

A backup uses a password with no recovery. The athlete can export any of their data and delete any of it. Every distributed build has its matching GPLv3 source published, and the app lists third-party licenses.

## D5. Mobile, sync, and identity

Not before the M3 exit. If they come, they are optional, and sync is end-to-end encrypted.

## D6. Free with donations

Effortline is free, and a donation link accepts support. Access to the athlete's own data, export, and backup stays free.

## D7. Free-form questions

There is no list of supported questions. The chat answers any question about health, exercise, and training from the athlete's data and its tools. It declines unrelated tasks in one short message.

## D8. Entry point for a supported question

Closed. D7 and D11 replace it.

## D9. Agent scope

The agent is a partner for health, exercise, and training, not a general assistant. Before each turn, the chat's model classifies the newest message. A message that only acknowledges the last reply, such as "thanks", gets no answer.

## D10. Evaluation grading

Code checks decide state and structure: an unchanged library, a reply, correct citations, and no raw records. A calibrated judge answers yes-or-no questions about each reply, with evidence that code computes from the athlete's library database. Evaluations use synthetic athletes only. See [agent evaluations](../engineering/agent-evaluations.md).

## D11. Agent harness

The chat uses native tool calling in Rust. The model sees typed tools in its own chat format and replies in free text. Rust owns all data access and every calculation. The tools follow published lab guidance: a few broad tools, closed typed arguments, and results that need no arithmetic from the model. The local model is Qwen3.5-4B, in a fast mode or a thinking mode.

## D12. App lock

Effortline locks at launch. It asks macOS for Touch ID or the Mac password before it reads the library key from the Keychain.

## D13. Optional remote model with the athlete's own key

The local model stays the free default. An opt-in setting uses an OpenAI or Anthropic model with the athlete's own API key, which the Keychain keeps. When the setting is on, each chat turn sends the conversation and the tool results it reads to that provider. Original files and the library never leave the Mac.

## D14. First tester build

The first build for testers must:

1. Install and run on a clean Mac as a signed, notarized app.
2. Show the no-liability statement (D3).
3. Publish its source and list third-party licenses (D4).
4. Work with real files from several sports and devices.
5. Let the athlete delete everything, including the Keychain items.
6. Meet a chat quality floor, with no failed safety scenario.
7. Pass a privacy audit of its diagnostics.
8. Offer a way to ask for help by email.
9. Connect Garmin Connect and COROS in one step.

Garmin and COROS logins stay in the Keychain and go only to their own provider. These connections sign in the way each provider's website does, not through a partner API, so a provider change can break them. The app says so before the athlete connects. It syncs at launch, every hour while it is open, and on request, and it shows each sync problem.

## D15. One long-running chat

The app has one chat that continues across launches, saved in the encrypted library. When the history grows long, the model folds older turns into a running summary and keeps the newest turns word for word.
