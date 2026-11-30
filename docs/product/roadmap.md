# Roadmap

This page says what Effortline does now and what comes next, in broad strokes. It has no dates, and plans can change as testers use the app. The choices behind it are in the [decision log](../decisions/README.md).

## M1: the first tester release

An Apple Silicon Mac app that answers questions about your own training from your own data.

Built on `main`:

- Chat about health, exercise, and training, with a free model on your Mac or your own OpenAI or Anthropic key (D13).
- FIT import for every sport into an encrypted library, and zip or folder import of a Garmin or COROS export.
- Garmin Connect and COROS sign-in, with sync at launch, every hour while the app is open, and on request. The app shows each sync problem.
- Rust tools that calculate every number and cite the source activities.
- App lock with Touch ID or the Mac password (D12).
- Delete everything, the license list, and Get help by email.

Before the first release (D14):

- A check with real files from several sports and devices.
- A signed, notarized build.
- A privacy audit of the release build's diagnostics.
- A test on a clean Mac.

After the first release, M1 adds library browsing, saved answers, encrypted backup and restore with a password, export of any data, and a donation link.

## Later

- **M2: goals and athlete context.** Goals with dates and priorities, preferences, and memory that keeps what the athlete said apart from what the data shows. The athlete can edit, export, and delete each of them.
- **M3: training decisions.** Recommendations that account for goals and training load, as proposals with their reasons and evidence.
- **M4: planning in the app.** Planned workouts that change only with the athlete's approval, with undo.
- **Windows and Linux.** The core and backup format stay portable for later adapters.

Other ideas, such as routes or coordination with other athletes, are not commitments.
