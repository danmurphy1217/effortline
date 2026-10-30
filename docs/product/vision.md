# Product vision

**Status:** direction approved by the founder on 2026-10-29. The choices behind it are in the [decision log](../decisions/README.md). The [roadmap](roadmap.md) says what is built and what comes next.

## North star

Build the best intelligent training and exploration companion for endurance athletes. It should fit the diverse needs of any athlete, whatever their sports, goals, and data ([D2](../decisions/README.md#d2-every-endurance-athlete)).

The wedge is not generic AI chat. It is athlete-owned history, measures that code calculates, context that the athlete can correct, and decisions that the athlete approves. Start with local training-history intelligence. Earn the right to expand into planning, route exploration, and coordination.

## The problem

Training history is spread across devices and platforms, and the platform usually holds it. Most tools give summaries, not decisions. AI coaching tools can state numbers or causes that no source supports. Effortline keeps the athlete's history on their device, calculates measures in code, links measured claims to source activities, coaches from that evidence, and shows what it does not know.

## Five principles

1. **The athlete owns their data, not the platform.** Keep original files and their provenance. The athlete can export any data and delete any data ([D4](../decisions/README.md#d4-backup-export-and-deletion)).
2. **The goal is the fundamental unit, not the activity.** Activities are evidence toward goals. Structured goals arrive in M2.
3. **Recommend decisions, not just summaries.** Coach from the evidence ([D3](../decisions/README.md#d3-coaching-and-liability)). Keep observations, interpretations, recommendations, proposed actions, and approved actions distinct.
4. **Community serves the athlete, not engagement metrics.** Any coordination is opt-in and later. There is no feed.
5. **AI is native but mostly invisible.** Code calculates. The model interprets, coaches, and chooses tools, with evidence and uncertainty.

## How the agent works

Chat leads the experience. Users type any question ([D7](../decisions/README.md#d7-free-form-questions)). There is no list of supported questions, and Effortline does not route or restrict what users ask. The model answers with a small, flexible set of typed tools over the athlete's own data. The tools take sport and other filters as parameters, so a new sport needs no new tool. Rust calculates every number about the athlete's data. The model explains, coaches, and asks a question when it needs one.

The goal is not to restrict the model. The goal is a model that works safely with the information it has and gets better over time. Safety comes from how the tools work: they are typed, bounded, and read-only unless the athlete approves a change. They return citations and state missing data. Evaluations across varied athletes and sports check the results.

The agent is a useful, lively partner for questions about health, exercise, and training, not a general personal assistant ([D9](../decisions/README.md#d9-agent-scope)). Coaching comes with a clear statement that Effortline takes no liability for its guidance. Over time the agent learns the athlete's goals and preferences (M2). Later, an athlete may save personal skills that combine approved tools. The [architecture](../engineering/architecture.md#local-agent-boundaries) sets the technical boundaries.

## Promise

- **Local-first is a permanent floor** ([D1](../decisions/README.md#d1-local-first-floor)). Effortline works offline, with no account, and never sends athlete data for remote inference. Optional features may come later from user feedback. Each one needs its own decision, is off by default, and says what leaves the device.
- **Free** ([D6](../decisions/README.md#d6-free-with-donations)). Local inference costs nothing to run, so there is no subscription. A "buy me a coffee" link accepts donations. Access to the athlete's own data, export, and backup stays free.
- **Evidence.** Every measured claim links to source activities. Missing data stays missing.

## Non-goals now

- A social feed, engagement metrics, or a public profile.
- A required account, cloud sync, or a mobile app ([D5](../decisions/README.md#d5-mobile-sync-and-identity)). Remote inference of athlete data is excluded permanently by the promise above.
- A general personal assistant.
- Guarantees about safety or results.
- Changes to plans or records without the athlete's approval.
- Routes, weather, trail conditions, or coordination before their milestones.

## Future hypotheses

M5 (outdoor exploration) and M6 (consent-first coordination) are hypotheses, not commitments. The founder's stretch goal for M5 is an agent that plans routes from an athlete's requirements, such as a trail run reachable from New York City or a waterfront loop around Manhattan, then builds a GPX file the athlete can use and share. Validate demand after M2 and M3. Each would add a network data flow, so each needs its own decision under [D1](../decisions/README.md#d1-local-first-floor).
