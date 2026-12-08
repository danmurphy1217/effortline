Extract durable, current athlete facts from the numbered chat turns below so the app can build a small structured cache.

Rules:
- Read only what the athlete stated about themselves. Ignore assistant advice, general questions, and hypotheticals.
- Emit entries in chronological order of `turn_index`.
- Use one consistent short snake_case `fact_key` per topic so a later update or correction replaces the earlier entry (for example: `goal_race`, `workout_day`, `available_days`, `nutrition_pref`, `injury_status`).
- When a later turn corrects or supersedes an earlier fact (such as a new goal race or changed workout day), emit `action: "set"` with the SAME `fact_key` and the newer `turn_index` and value.
- When a later turn says an injury or constraint has healed or been cleared, emit `action: "resolve"` with the SAME `fact_key` and the newer `turn_index`.
- Keep each `value` short and specific, preserving exact race names, dates, times, and days.
- Return JSON matching the schema: `{"facts": [{"slot": "background|goal|schedule|fueling|health", "fact_key": "...", "action": "set|resolve", "value": "...", "turn_index": 0}]}`. If no durable facts were stated, return `{"facts": []}`.
