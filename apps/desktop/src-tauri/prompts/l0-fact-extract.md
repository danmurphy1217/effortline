Extract durable, current athlete facts from the numbered chat turns below to update a small structured cache.

Rules:
- Read only what the athlete stated about themselves. Ignore assistant advice, general questions, and hypotheticals.
- Existing cached keys (if any) are shown at the top. When a new turn updates, corrects, or resolves an existing topic, reuse its EXACT `fact_key` so the newer turn replaces or resolves the older entry.
- Emit entries in chronological order of `turn_index`.
- Use short snake_case `fact_key` names (for example: `goal_race`, `workout_day`, `available_days`, `nutrition_pref`, `injury_status`).
- When a turn corrects or supersedes an earlier fact (such as switching a race, schedule day, or preference), emit `action: "set"` with the SAME `fact_key` and the newer `turn_index` and value.
- When a turn says an injury or constraint has healed or been cleared, emit `action: "resolve"` with the SAME `fact_key` and the newer `turn_index`.
- Make each `value` a short, self-contained phrase that names its subject (e.g., `"Long bike rides on Friday mornings"`, not just `"Friday mornings"`), grounded literally in that exact `turn_index`. Never invent facts or cite an unrelated `turn_index`.
- Return JSON matching the schema: `{"facts": [{"slot": "background|goal|schedule|fueling|health", "fact_key": "...", "action": "set|resolve", "value": "...", "turn_index": 0}]}`. If no durable facts were stated in these turns, return `{"facts": []}`.
