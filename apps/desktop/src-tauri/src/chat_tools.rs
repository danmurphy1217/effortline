//! The chat's two tools (D11, D15, D17):
//! - `read_training_data`: reads the athlete's saved activities and measures from encrypted storage.
//! - `search_chat_history`: bounded read-only search over eligible earlier chat turns via `memlayers`
//!   L1 FTS5, returning dated verbatim excerpts with stable `turn:{index}` IDs (never activity
//!   citations).
//!
//! Every argument is closed and typed (`#[serde(deny_unknown_fields)]`). `read_training_data`
//! requires every field in schema order for strict mode; `search_chat_history` requires only
//! `query` (optional `from_date` / `to_date` with `strict: false` on OpenAI Responses API) so
//! small local models do not invent date bounds when none were named.

use effortline_core::fit_import::Sport;
use effortline_core::library::{ActivityLibrary, DeviceId};
use effortline_core::memory_layers::{
    HistorySearchRequest, HistorySpeaker, SpeakerFilter, MAX_SEARCH_LIMIT,
};
use effortline_core::toolset::{
    change, find_activities, list_activities, read_activities, read_activity, ActivityFilter,
    ActivityRow, ListOrder, PeriodSummary, ToolError, MAX_FIND_RESULTS, MAX_WEEKLY_VOLUME_WEEKS,
};
use serde::{Deserialize, Serialize};

pub(super) const READ_TRAINING_DATA: &str = "read_training_data";
pub(super) const SEARCH_CHAT_HISTORY: &str = "search_chat_history";
const READ_DESCRIPTION: &str = include_str!("../prompts/chat-tool-read-training-data.md");
const SEARCH_HISTORY_DESCRIPTION: &str =
    include_str!("../prompts/chat-tool-search-chat-history.md");
/// Per-turn budget on `search_chat_history` calls and serialized payload size.
const MAX_HISTORY_SEARCH_CALLS: usize = 2;
const MAX_HISTORY_RESPONSE_CHARS: usize = 1_400;
/// Activities one full read lists. Small pages keep results within a small model's context.
/// The most activities one read lists.
const MAX_LIMIT: usize = 20;
const DETAIL_SAMPLES: usize = 20;
/// When several activities match a detail read, it names at most this many.
const LISTED_MATCHES: usize = 10;
const MAX_RANGE_DAYS: i64 = 3650;
const DAY_MS: i64 = 86_400_000;
const METERS_PER_MILE: f64 = 1_609.344;
const DATE_PATTERN: &str = "^[0-9]{4}-[0-9]{2}-[0-9]{2}$";
const TIME_PATTERN: &str = "^[0-9]{2}:[0-9]{2}$";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum SportArg {
    Running,
    Cycling,
    Swimming,
    Walking,
    Hiking,
    Rowing,
    CrossCountrySkiing,
    StrengthTraining,
    Other,
}

impl SportArg {
    const NAMES: [&'static str; 9] = [
        "running",
        "cycling",
        "swimming",
        "walking",
        "hiking",
        "rowing",
        "cross_country_skiing",
        "strength_training",
        "other",
    ];

    fn sport(self) -> Sport {
        match self {
            Self::Running => Sport::Running,
            Self::Cycling => Sport::Cycling,
            Self::Swimming => Sport::Swimming,
            Self::Walking => Sport::Walking,
            Self::Hiking => Sport::Hiking,
            Self::Rowing => Sport::Rowing,
            Self::CrossCountrySkiing => Sport::CrossCountrySkiing,
            Self::StrengthTraining => Sport::StrengthTraining,
            Self::Other => Sport::Other,
        }
    }
}

fn sport_name(sport: Sport) -> &'static str {
    match sport {
        Sport::Running => "running",
        Sport::Cycling => "cycling",
        Sport::Swimming => "swimming",
        Sport::Walking => "walking",
        Sport::Hiking => "hiking",
        Sport::Rowing => "rowing",
        Sport::CrossCountrySkiing => "cross_country_skiing",
        Sport::StrengthTraining => "strength_training",
        Sport::Other => "other",
        Sport::Unknown => "unknown",
    }
}

/// The tool's arguments: one read.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    request: ReadRequest,
}

/// One kind of read. The schema requires every field; null means any.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ReadRequest {
    Activities(ActivitiesRequest),
    ActivityDetail {
        date: Option<String>,
        sport: Option<SportArg>,
        start_time: Option<String>,
    },
}

/// A read of the activities in a range of local dates.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivitiesRequest {
    days: i64,
    end_date: String,
    sport: Option<SportArg>,
    page: usize,
    compare_with_previous: bool,
    order: Order,
    limit: usize,
}

/// How the listed activities are ordered: only these values are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Order {
    Newest,
    MostClimbing,
    Longest,
}

impl Order {
    const NAMES: [&'static str; 3] = ["newest", "most_climbing", "longest"];

    fn list_order(self) -> ListOrder {
        match self {
            Self::Newest => ListOrder::Newest,
            Self::MostClimbing => ListOrder::MostClimbing,
            Self::Longest => ListOrder::Longest,
        }
    }

    fn words(self) -> &'static str {
        match self {
            Self::Newest => "newest first",
            Self::MostClimbing => "most elevation gain first",
            Self::Longest => "longest distance first",
        }
    }
}

#[derive(Serialize)]
struct ActivitiesResult {
    kind: &'static str,
    from: String,
    to: String,
    count: usize,
    sports: Vec<SportResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    weeks: Vec<WeekResult>,
    /// The range before, in brief; each sport's change from it is under `sports`.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<PreviousResult>,
    devices: Vec<DeviceResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    activities: Vec<ActivityResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    before_range: Vec<ActivityResult>,
    /// Facts about the read itself, such as the page or rows left out.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    analysis_version: u32,
}

#[derive(Serialize)]
struct PreviousResult {
    from: String,
    to: String,
    count: usize,
}

#[derive(Serialize)]
struct SportResult {
    sport: &'static str,
    count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    /// The median of each activity's average pace, named so it is not read as one activity's.
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
    activities_without_heart_rate: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    /// With compare_with_previous, the change from the same sport in the range before.
    #[serde(skip_serializing_if = "Option::is_none")]
    change_from_previous: Option<SportChangeResult>,
}

#[derive(Serialize)]
struct SportChangeResult {
    count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
}

#[derive(Serialize)]
struct WeekResult {
    from: String,
    count: usize,
    km: f64,
    minutes: f64,
}

#[derive(Serialize)]
struct DeviceResult {
    device: String,
    first: String,
    last: String,
    count: usize,
}

#[derive(Serialize)]
struct ActivityResult {
    sport: &'static str,
    date: String,
    start_time: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    /// Average pace for every sport but cycling, so the model does not divide.
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    heart_rate_coverage: f64,
    altitude_coverage: f64,
    /// The recording device as the FIT file numbers it, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    device: Option<String>,
    /// Elevation gain in meters, when the activity recorded altitude.
    #[serde(skip_serializing_if = "Option::is_none")]
    climb_m: Option<f64>,
}

#[derive(Serialize)]
struct SampleResult {
    minute: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heart_rate: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    altitude_m: Option<f64>,
}

#[derive(Serialize)]
struct DetailResult {
    kind: &'static str,
    activity: ActivityResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heart_rate_bpm: Option<f64>,
    samples: Vec<SampleResult>,
}

/// A detail read that matched no activity, or several: nothing is read.
#[derive(Serialize)]
struct MatchesResult {
    kind: &'static str,
    matches: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    activities: Vec<ActivityResult>,
    note: String,
}

/// The result of one tool call: text for the model, and the source IDs it rests on.
pub(super) struct ToolCallOutcome {
    pub(super) ok: bool,
    pub(super) text: String,
    pub(super) citations: Vec<String>,
    /// True when the citations back measured facts, not only a list of candidates.
    pub(super) measured: bool,
}

impl ToolCallOutcome {
    pub(super) fn error(text: impl Into<String>) -> Self {
        Self {
            ok: false,
            text: text.into(),
            citations: Vec::new(),
            measured: false,
        }
    }
}

/// Closed, typed arguments for `search_chat_history`. No `limit` parameter is exposed to the model;
/// Rust enforces bounded top-K retrieval (`MAX_SEARCH_LIMIT`) and newest-first ordering.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchChatHistoryArgs {
    query: String,
    #[serde(default)]
    from_date: Option<String>,
    #[serde(default)]
    to_date: Option<String>,
}

#[derive(Serialize)]
struct HistorySearchResult {
    hits: Vec<HistorySearchHitView>,
    note: String,
}

#[derive(Serialize)]
struct HistorySearchHitView {
    event_id: String,
    day: String,
    speaker: &'static str,
    excerpt: String,
}

/// The chat's tools over one library, with the athlete's calendar and per-turn history search budget.
pub(super) struct LibraryTools<'a> {
    library: &'a ActivityLibrary,
    calendar: Calendar,
    history_search_calls: usize,
}

impl<'a> LibraryTools<'a> {
    #[cfg(test)]
    pub(super) fn new(library: &'a ActivityLibrary, calendar: Calendar) -> Self {
        Self {
            library,
            calendar,
            history_search_calls: 0,
        }
    }

    pub(super) fn with_history_search_calls(
        library: &'a ActivityLibrary,
        calendar: Calendar,
        history_search_calls: usize,
    ) -> Self {
        Self {
            library,
            calendar,
            history_search_calls,
        }
    }

    pub(super) fn history_search_calls(&self) -> usize {
        self.history_search_calls
    }

    /// Run one tool by name with the model's JSON arguments.
    pub(super) fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        let result = match name {
            READ_TRAINING_DATA => {
                parse::<ReadArgs>(arguments).and_then(|args| match args.request {
                    ReadRequest::Activities(request) => self.activities(&request),
                    ReadRequest::ActivityDetail {
                        date,
                        sport,
                        start_time,
                    } => self.activity_detail(date.as_deref(), sport, start_time.as_deref()),
                })
            }
            SEARCH_CHAT_HISTORY => {
                parse::<SearchChatHistoryArgs>(arguments).and_then(|args| self.search_history(args))
            }
            _ => Err(format!("There is no tool named {name}.")),
        };
        result.unwrap_or_else(ToolCallOutcome::error)
    }

    fn search_history(&mut self, args: SearchChatHistoryArgs) -> Result<ToolCallOutcome, String> {
        if self.history_search_calls >= MAX_HISTORY_SEARCH_CALLS {
            return Err(format!(
                "Chat history search limit reached ({MAX_HISTORY_SEARCH_CALLS} calls per turn). \
                 Answer from the excerpts and facts already retrieved."
            ));
        }
        let query = args.query.trim();
        if query.is_empty() {
            return Err("query must not be empty.".to_owned());
        }
        let from_date = args
            .from_date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|value| {
                day(value, "from_date")?;
                Ok::<String, String>(value.to_owned())
            })
            .transpose()?;
        let to_date = args
            .to_date
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|value| {
                day(value, "to_date")?;
                Ok::<String, String>(value.to_owned())
            })
            .transpose()?;

        self.history_search_calls += 1;
        let mut hits = self
            .library
            .search_conversation_history(&HistorySearchRequest {
                query: query.to_owned(),
                from_date,
                to_date,
                speaker: SpeakerFilter::Any,
                limit: MAX_SEARCH_LIMIT,
            })
            .map_err(|_| "Chat history could not be searched right now.".to_owned())?;
        // Present matching excerpts newest-first so current-state questions see latest facts first.
        hits.sort_by(|a, b| {
            b.day
                .cmp(&a.day)
                .then_with(|| b.turn_index.cmp(&a.turn_index))
        });

        const FOUND_NOTE: &str = "Dated excerpts from earlier eligible chat turns (newest first). \
             Prefer the newest dated statement when earlier and later turns disagree.";
        let mut views = Vec::new();
        for hit in hits {
            let speaker = match hit.speaker {
                HistorySpeaker::Athlete => "athlete",
                HistorySpeaker::Assistant => "assistant",
            };
            views.push(HistorySearchHitView {
                event_id: hit.event_id,
                day: hit.day,
                speaker,
                excerpt: hit.excerpt,
            });
            let candidate = HistorySearchResult {
                hits: views
                    .iter()
                    .map(|v| HistorySearchHitView {
                        event_id: v.event_id.clone(),
                        day: v.day.clone(),
                        speaker: v.speaker,
                        excerpt: v.excerpt.clone(),
                    })
                    .collect(),
                note: FOUND_NOTE.to_owned(),
            };
            let serialized = serde_json::to_string(&candidate).unwrap_or_default();
            if serialized.chars().count() > MAX_HISTORY_RESPONSE_CHARS && views.len() > 1 {
                views.pop();
                break;
            }
        }

        let note = if views.is_empty() {
            "No matching earlier chat messages were found.".to_owned()
        } else {
            FOUND_NOTE.to_owned()
        };
        let text = serde_json::to_string(&HistorySearchResult { hits: views, note })
            .map_err(|_| "Chat history results could not be formatted.".to_owned())?;
        Ok(ToolCallOutcome {
            ok: true,
            text,
            citations: Vec::new(),
            measured: false,
        })
    }

    fn activities(&self, request: &ActivitiesRequest) -> Result<ToolCallOutcome, String> {
        let &ActivitiesRequest {
            days,
            ref end_date,
            sport,
            page,
            compare_with_previous,
            order,
            limit,
        } = request;
        if !(1..=MAX_RANGE_DAYS).contains(&days) {
            return Err(format!("days must be from 1 to {MAX_RANGE_DAYS}."));
        }
        // Rust does the date arithmetic, so the model only counts days and copies a date.
        let end = day(end_date, "end_date")?;
        let start = end - (days - 1) * DAY_MS;
        if page == 0 {
            return Err("page starts at 1.".into());
        }
        if limit > MAX_LIMIT {
            return Err(format!("limit must be from 0 to {MAX_LIMIT}."));
        }
        let read = read_activities(
            self.library,
            self.calendar.unix_ms(start),
            self.calendar.unix_ms(end + DAY_MS),
            sport.map(SportArg::sport),
            compare_with_previous,
        )
        .map_err(tool_error)?;
        let mut notes = Vec::new();
        let listed = if limit == 0 {
            Vec::new()
        } else {
            let pages = read.activities.len().div_ceil(limit).max(1);
            notes.push(if page > pages {
                format!("Page {page} is past the last page, {pages}.")
            } else {
                format!("Page {page} of {pages}, {}.", order.words())
            });
            list_activities(self.library, &read.activities, order.list_order())
                .map_err(tool_error)?
                .iter()
                .skip((page - 1) * limit)
                .take(limit)
                .map(|listed| ActivityResult {
                    climb_m: listed.elevation_gain_m.map(f64::round),
                    ..self.row(&listed.activity)
                })
                .collect()
        };
        if read.activities.is_empty() {
            notes.push(if read.before_range.is_empty() {
                "No activities match in this range or before it.".into()
            } else {
                "No activities match in this range; before_range lists the newest matches before it."
                    .into()
            });
        } else if read.range.weeks.is_empty() {
            notes.push(format!(
                "Weekly volume is given only for ranges of up to {MAX_WEEKLY_VOLUME_WEEKS} weeks."
            ));
        }
        let mut citations = read.range.citations.clone();
        if let Some(previous) = &read.previous {
            citations.extend(previous.citations.iter().cloned());
        }
        citations.extend(read.before_range.iter().map(|row| row.source_id.clone()));
        let result = ActivitiesResult {
            kind: "activities",
            from: self.calendar.date(read.range.from_unix_ms),
            to: self.calendar.date(read.range.to_unix_ms - 1),
            count: read.range.citations.len(),
            sports: self.sports(&read.range, read.previous.as_ref()),
            weeks: read
                .range
                .weeks
                .iter()
                .map(|week| WeekResult {
                    from: self.calendar.date(week.from_unix_ms),
                    count: week.activities,
                    km: round(week.distance_m / 1000.0, 1),
                    minutes: round(week.duration_seconds as f64 / 60.0, 0),
                })
                .collect(),
            previous: read.previous.as_ref().map(|previous| PreviousResult {
                from: self.calendar.date(previous.from_unix_ms),
                to: self.calendar.date(previous.to_unix_ms - 1),
                count: previous.citations.len(),
            }),
            devices: read
                .devices
                .iter()
                .map(|used| DeviceResult {
                    device: used
                        .device
                        .map(device_name)
                        .unwrap_or_else(|| "not recorded".into()),
                    first: self.calendar.date(used.first_unix_ms),
                    last: self.calendar.date(used.last_unix_ms),
                    count: used.activities,
                })
                .collect(),
            activities: listed,
            before_range: read.before_range.iter().map(|row| self.row(row)).collect(),
            note: (!notes.is_empty()).then(|| notes.join(" ")),
            analysis_version: read.analysis_version,
        };
        outcome(&result, citations, true)
    }

    fn activity_detail(
        &self,
        date: Option<&str>,
        sport: Option<SportArg>,
        start_time: Option<&str>,
    ) -> Result<ToolCallOutcome, String> {
        let sport = sport.map(SportArg::sport);
        let minute = start_time
            .map(|text| {
                parse_time(text).ok_or_else(|| format!("Invalid start_time {text}; use HH:MM."))
            })
            .transpose()?;
        let rows = match date {
            None if minute.is_some() => return Err("Give the date with start_time.".into()),
            None => {
                let any_date = ActivityFilter {
                    sport,
                    ..ActivityFilter::default()
                };
                find_activities(self.library, &any_date, 1)
                    .map_err(tool_error)?
                    .activities
            }
            Some(text) => {
                let start = day(text, "date")?;
                let that_day = ActivityFilter {
                    sport,
                    from_unix_ms: Some(self.calendar.unix_ms(start)),
                    to_unix_ms: Some(self.calendar.unix_ms(start + DAY_MS)),
                    ..ActivityFilter::default()
                };
                find_activities(self.library, &that_day, MAX_FIND_RESULTS)
                    .map_err(tool_error)?
                    .activities
                    .into_iter()
                    .filter(|row| {
                        minute.is_none_or(|minute| self.minute_of_day(row.start_unix_ms) == minute)
                    })
                    .collect()
            }
        };
        match rows.as_slice() {
            [row] => self.detail(row),
            [] => outcome(
                &MatchesResult {
                    kind: "activity_detail",
                    matches: 0,
                    activities: Vec::new(),
                    note: "No activity matches.".into(),
                },
                Vec::new(),
                false,
            ),
            several => outcome(
                &MatchesResult {
                    kind: "activity_detail",
                    matches: several.len(),
                    activities: several
                        .iter()
                        .take(LISTED_MATCHES)
                        .map(|row| self.row(row))
                        .collect(),
                    note: format!(
                        "{} activities match, so none was read; read one by its start_time.",
                        several.len()
                    ),
                },
                Vec::new(),
                false,
            ),
        }
    }

    fn detail(&self, row: &ActivityRow) -> Result<ToolCallOutcome, String> {
        let detail =
            read_activity(self.library, &row.source_id, DETAIL_SAMPLES).map_err(tool_error)?;
        let samples = detail
            .samples
            .iter()
            .map(|sample| SampleResult {
                minute: round(sample.offset_seconds / 60.0, 1),
                km: sample.distance_m.map(|meters| round(meters / 1000.0, 2)),
                heart_rate: sample.heart_rate_bpm,
                altitude_m: sample.altitude_m.map(|meters| round(meters, 1)),
            })
            .collect();
        outcome(
            &DetailResult {
                kind: "activity_detail",
                activity: self.row(&detail.activity),
                elevation_gain_m: detail.elevation_gain_m.map(|meters| round(meters, 0)),
                heart_rate_bpm: detail.heart_rate_bpm.map(|bpm| round(bpm, 0)),
                samples,
            },
            vec![row.source_id.clone()],
            true,
        )
    }

    fn row(&self, row: &ActivityRow) -> ActivityResult {
        ActivityResult {
            sport: sport_name(row.sport),
            date: self.calendar.date(row.start_unix_ms),
            start_time: self.clock_time(row.start_unix_ms),
            minutes: round(row.duration_seconds as f64 / 60.0, 1),
            km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
            pace: row
                .average_pace_s_per_km
                .filter(|_| row.sport != Sport::Cycling)
                .map(|seconds| pace_text(seconds, row.sport == Sport::Swimming)),
            heart_rate_coverage: round(row.heart_rate_coverage, 2),
            altitude_coverage: round(row.altitude_coverage, 2),
            device: row.device.map(device_name),
            climb_m: None,
        }
    }

    /// Each sport's totals, and with `before`, the change from the range before.
    fn sports(&self, period: &PeriodSummary, before: Option<&PeriodSummary>) -> Vec<SportResult> {
        period
            .sports
            .iter()
            .map(|part| {
                let swims = part.sport == Sport::Swimming;
                SportResult {
                    sport: sport_name(part.sport),
                    count: part.activities,
                    km: part.distance.value.map(|meters| round(meters / 1000.0, 1)),
                    minutes: part.duration.value.map(|seconds| round(seconds / 60.0, 0)),
                    median_pace: part
                        .median_pace
                        .value
                        .map(|seconds| pace_text(seconds, swims)),
                    median_heart_rate: part.median_heart_rate.value.map(|bpm| round(bpm, 0)),
                    activities_without_heart_rate: part.median_heart_rate.missing,
                    elevation_gain_m: part.elevation_gain.value.map(|meters| round(meters, 0)),
                    change_from_previous: before
                        .and_then(|before| before.sports.iter().find(|old| old.sport == part.sport))
                        .map(|old| SportChangeResult {
                            count: part.activities as i64 - old.activities as i64,
                            km: change(&part.distance, &old.distance)
                                .map(|difference| round(difference.difference / 1000.0, 1)),
                            minutes: change(&part.duration, &old.duration)
                                .map(|difference| round(difference.difference / 60.0, 0)),
                            median_pace: change(&part.median_pace, &old.median_pace)
                                .map(|difference| pace_change_text(difference.difference, swims)),
                            median_heart_rate: change(
                                &part.median_heart_rate,
                                &old.median_heart_rate,
                            )
                            .map(|difference| round(difference.difference, 0)),
                        }),
                }
            })
            .collect()
    }

    fn minute_of_day(&self, unix_ms: i64) -> i64 {
        self.calendar.wall_ms(unix_ms).rem_euclid(DAY_MS) / 60_000
    }

    /// A local start time, HH:MM.
    fn clock_time(&self, unix_ms: i64) -> String {
        let minute = self.minute_of_day(unix_ms);
        format!("{:02}:{:02}", minute / 60, minute % 60)
    }
}

/// A device as the FIT profile names its maker, such as "Coros, product 824", or by number.
fn device_name(device: DeviceId) -> String {
    match device.manufacturer_name() {
        Some(maker) => format!("{maker}, product {}", device.product),
        None => format!(
            "manufacturer {}, product {}",
            device.manufacturer, device.product
        ),
    }
}

/// A pace change in words: lower seconds per km is faster.
fn pace_change_text(seconds_per_km: f64, swims: bool) -> String {
    let (seconds, per) = if swims {
        (seconds_per_km / 10.0, "per 100 m")
    } else {
        (seconds_per_km, "per km")
    };
    if seconds.round() == 0.0 {
        return "about the same pace".into();
    }
    let direction = if seconds < 0.0 { "faster" } else { "slower" };
    format!("{} {direction}", pace_string(seconds.abs(), per))
}

/// A pace per km and per mile, or per 100 m for swims.
fn pace_text(seconds_per_km: f64, swims: bool) -> String {
    if swims {
        pace_string(seconds_per_km / 10.0, "per 100 m")
    } else {
        format!(
            "{} ({})",
            pace_string(seconds_per_km, "per km"),
            pace_string(seconds_per_km * METERS_PER_MILE / 1000.0, "per mile")
        )
    }
}

fn parse<T: for<'de> Deserialize<'de>>(arguments: &str) -> Result<T, String> {
    serde_json::from_str(arguments).map_err(|error| format!("Invalid arguments: {error}."))
}

fn outcome(
    result: &impl Serialize,
    citations: Vec<String>,
    measured: bool,
) -> Result<ToolCallOutcome, String> {
    Ok(ToolCallOutcome {
        ok: true,
        text: serde_json::to_string(result).map_err(|_| "The result could not be written.")?,
        citations,
        measured,
    })
}

fn tool_error(error: ToolError) -> String {
    match error {
        ToolError::InvalidRequest(field) => format!("The {field} is out of range."),
        ToolError::NotFound => "That activity is not in the library.".into(),
        ToolError::Library(_) => "The saved history could not be read.".into(),
    }
}

/// A YYYY-MM-DD day's start on the local clock, or an error that names the field.
fn day(text: &str, field: &str) -> Result<i64, String> {
    parse_date(text).ok_or_else(|| format!("Invalid {field} {text}; use YYYY-MM-DD."))
}

/// Minutes after midnight for HH:MM.
fn parse_time(text: &str) -> Option<i64> {
    let (hours, minutes) = text.trim().split_once(':')?;
    let hours: i64 = hours.parse().ok()?;
    let minutes: i64 = minutes.parse().ok()?;
    ((0..24).contains(&hours) && (0..60).contains(&minutes)).then_some(hours * 60 + minutes)
}

fn read_training_data_tool_schema() -> serde_json::Value {
    // Order matters. llama.cpp's tool-call grammar writes the fields in the order listed here,
    // so they follow how a person states a question: what, when, which sport, how much.
    let sport = |description: &str| {
        serde_json::json!({
            "anyOf": [{"type": "string", "enum": SportArg::NAMES}, {"type": "null"}],
            "description": description,
        })
    };
    let activities = serde_json::json!({
        "type": "object",
        "description": "Activities recorded in a range of local dates, from every device. Totals cover every match.",
        "properties": {
            "kind": {"type": "string", "enum": ["activities"]},
            "days": {"type": "integer", "minimum": 1, "maximum": MAX_RANGE_DAYS, "description": "How many days the range covers, ending on end_date: 7 for a week, 28 for 4 weeks."},
            "end_date": {"type": "string", "pattern": DATE_PATTERN, "description": "The last local date to read: today for a period that runs to now."},
            "sport": sport("One sport, or null for all."),
            "page": {"type": "integer", "minimum": 1, "description": "Which page to list: 1 is the first."},
            "compare_with_previous": {"type": "boolean", "description": "True to also read the range of the same length just before, with each total's change."},
            "order": {"type": "string", "enum": Order::NAMES, "description": "How the listed activities are ordered: newest first, most elevation gain first, or longest distance first."},
            "limit": {"type": "integer", "minimum": 0, "maximum": MAX_LIMIT, "description": format!("How many activities to list on each page, from 0 to {MAX_LIMIT}. 0 lists none; the totals always cover every match.")},
        },
        "required": ["kind", "days", "end_date", "sport", "page", "compare_with_previous", "order", "limit"],
        "additionalProperties": false,
    });
    let detail = serde_json::json!({
        "type": "object",
        "description": "One recorded activity in depth: device, elevation gain, median heart rate, and evenly spaced samples of minute, km, heart rate, and altitude. When several match, nothing is read and the result lists them.",
        "properties": {
            "kind": {"type": "string", "enum": ["activity_detail"]},
            "date": {"anyOf": [{"type": "string", "pattern": DATE_PATTERN}, {"type": "null"}], "description": "The activity's local date, or null for the most recent match."},
            "sport": sport("Its sport, or null for any."),
            "start_time": {"anyOf": [{"type": "string", "pattern": TIME_PATTERN}, {"type": "null"}], "description": "Its local start time, HH:MM, when several share a date; else null."},
        },
        "required": ["kind", "date", "sport", "start_time"],
        "additionalProperties": false,
    });
    serde_json::json!({
        "type": "function",
        "function": {
            "name": READ_TRAINING_DATA,
            "description": READ_DESCRIPTION.trim(),
            "parameters": {
                "type": "object",
                "properties": {
                    "request": {
                        "description": "The kind of data to read, with its filters.",
                        "anyOf": [activities, detail],
                    },
                },
                "required": ["request"],
                "additionalProperties": false,
            },
        },
    })
}

fn search_chat_history_tool_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": SEARCH_CHAT_HISTORY,
            "description": SEARCH_HISTORY_DESCRIPTION.trim(),
            "parameters": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Short search keywords.",
                    },
                    "from_date": {
                        "anyOf": [{"type": "null"}, {"type": "string", "pattern": DATE_PATTERN}],
                        "description": "Optional YYYY-MM-DD start date; omit unless named.",
                    },
                    "to_date": {
                        "anyOf": [{"type": "null"}, {"type": "string", "pattern": DATE_PATTERN}],
                        "description": "Optional YYYY-MM-DD end date; omit unless named.",
                    },
                },
                "required": ["query"],
                "additionalProperties": false,
            },
        },
    })
}

/// The live chat's registered tools (`read_training_data` and `search_chat_history`), in the
/// format the local and remote chat templates expect.
pub(super) fn tools_json() -> String {
    serde_json::json!([
        read_training_data_tool_schema(),
        search_chat_history_tool_schema(),
    ])
    .to_string()
}

/// Legacy single-tool schema (`read_training_data` only), retained strictly for `#[cfg(test)]`
/// historical `A_current` regression comparisons.
#[cfg(test)]
pub(super) fn training_data_only_tools_json() -> String {
    serde_json::json!([read_training_data_tool_schema()]).to_string()
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

fn pace_string(seconds: f64, per: &str) -> String {
    let total = seconds.round() as i64;
    format!("{}:{:02} {per}", total / 60, total % 60)
}

/// Days since 1970-01-01 for a civil date (proleptic Gregorian).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (year_of_era + era * 400 + i64::from(month <= 2), month, day)
}

/// How Unix times map to the athlete's calendar days. The app uses the Mac's time zone, so
/// "today" and every date follow the athlete's clock; tests and evaluations use UTC, so their
/// dates stay fixed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Calendar {
    Local,
    #[cfg(test)]
    Utc,
}

impl Calendar {
    /// The local clock time, as Unix milliseconds, at a Unix time.
    pub(super) fn wall_ms(self, unix_ms: i64) -> i64 {
        unix_ms + self.offset_ms(unix_ms)
    }

    /// The Unix time of a local clock time. In the hour that a clock change repeats or skips,
    /// it may be an hour off.
    fn unix_ms(self, wall_ms: i64) -> i64 {
        wall_ms - self.offset_ms(wall_ms - self.offset_ms(wall_ms))
    }

    fn offset_ms(self, unix_ms: i64) -> i64 {
        match self {
            #[cfg(test)]
            Self::Utc => 0,
            Self::Local => {
                use chrono::{Local, Offset, TimeZone};
                chrono::DateTime::from_timestamp_millis(unix_ms)
                    .map(|time| {
                        let offset = Local.offset_from_utc_datetime(&time.naive_utc()).fix();
                        i64::from(offset.local_minus_utc()) * 1000
                    })
                    .unwrap_or(0)
            }
        }
    }

    /// The calendar day of a Unix time, YYYY-MM-DD.
    pub(super) fn date(self, unix_ms: i64) -> String {
        date_string(self.wall_ms(unix_ms))
    }
}

/// The weekday of a YYYY-MM-DD date, so the model need not work it out.
pub(super) fn weekday(text: &str) -> Option<&'static str> {
    // 1970-01-01 was a Thursday.
    const NAMES: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    let days = parse_date(text)?.div_euclid(DAY_MS);
    Some(NAMES[days.rem_euclid(7) as usize])
}

/// The start of a YYYY-MM-DD day, in milliseconds on the clock it is read in.
fn parse_date(text: &str) -> Option<i64> {
    let mut parts = text.trim().splitn(3, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    (civil_from_days(days) == (year, month, day)).then_some(days * DAY_MS)
}

/// The UTC calendar day of a Unix millisecond time, as YYYY-MM-DD.
pub(super) fn date_string(unix_ms: i64) -> String {
    let (year, month, day) = civil_from_days(unix_ms.div_euclid(DAY_MS));
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_dates_follow_the_macs_clock() {
        use chrono::TimeZone;
        // Mid-January and mid-July are outside every clock change.
        for unix_ms in [1_768_478_400_000_i64, 1_784_116_800_000] {
            let wall = Calendar::Local.wall_ms(unix_ms);
            assert_eq!(
                Calendar::Local.unix_ms(wall),
                unix_ms,
                "the two directions agree"
            );
            let expected = chrono::Local
                .timestamp_millis_opt(unix_ms)
                .unwrap()
                .format("%Y-%m-%d")
                .to_string();
            assert_eq!(Calendar::Local.date(unix_ms), expected);
        }
        assert_eq!(Calendar::Utc.date(1_768_478_400_000), "2026-01-15");
    }

    #[test]
    fn dates_and_times_round_trip_and_reject_impossible_values() {
        let start = parse_date("2026-03-01").unwrap();
        assert_eq!(date_string(start), "2026-03-01");
        assert_eq!(date_string(start + DAY_MS - 1), "2026-03-01");
        assert_eq!(parse_date("2026-02-29"), None);
        assert_eq!(
            parse_date("2024-02-29").map(date_string).as_deref(),
            Some("2024-02-29")
        );
        assert_eq!(parse_date("26-3-1"), None);
        assert_eq!(parse_date("2026-13-01"), None);
        assert_eq!(parse_time("07:05"), Some(425));
        assert_eq!(weekday("2026-11-14"), Some("Saturday"));
        assert_eq!(weekday("2026-03-01"), Some("Sunday"));
        assert_eq!(weekday("2026-02-30"), None);
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(pace_string(325.4, "per km"), "5:25 per km");
        assert_eq!(pace_change_text(-20.4, false), "0:20 per km faster");
        assert_eq!(pace_change_text(100.0, true), "0:10 per 100 m slower");
        assert_eq!(pace_change_text(0.3, false), "about the same pace");
    }

    #[test]
    fn the_one_read_is_closed_typed_and_fully_required() {
        let activities = r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"page":1,"compare_with_previous":false,"order":"newest","limit":20}}"#;
        assert!(parse::<ReadArgs>(activities).is_ok());
        assert!(parse::<ReadArgs>(
            r#"{"request":{"kind":"activity_detail","date":null,"sport":"running","start_time":null}}"#
        )
        .is_ok());
        for invalid in [
            r#"{"request":{"kind":"activities","end_date":"2026-03-01","sport":null,"page":1,"compare_with_previous":false,"order":"newest","limit":20}}"#,
            r#"{"request":{"kind":"activities","start_date":"2026-02-02","days":28,"end_date":"2026-03-01","sport":null,"page":1,"compare_with_previous":false,"order":"newest","limit":20}}"#,
            r#"{"request":{"kind":"activity_detail","date":null,"sport":"curling","start_time":null}}"#,
            r#"{"request":{"kind":"activity_detail","date":null,"sport":null,"start_time":null,"id":"A1"}}"#,
            r#"{"request":{"kind":"routes"}}"#,
            r#"{"kind":"activities"}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"page":1,"compare_with_previous":false,"order":"highest","limit":20}}"#,
            r#"{"request":{"kind":"activities","days":28,"end_date":"2026-03-01","sport":null,"page":1,"compare_with_previous":false}}"#,
        ] {
            assert!(parse::<ReadArgs>(invalid).is_err(), "{invalid}");
        }

        // The schema offers exactly the orders the request accepts.
        for name in Order::NAMES {
            assert!(
                serde_json::from_value::<Order>(name.into()).is_ok(),
                "{name}"
            );
        }

        let tools: serde_json::Value = serde_json::from_str(&tools_json()).unwrap();
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 2, "read_training_data and search_chat_history");
        assert_eq!(tools[0]["function"]["name"], READ_TRAINING_DATA);
        assert_eq!(tools[1]["function"]["name"], SEARCH_CHAT_HISTORY);
        // `search_chat_history` must be closed, typed, require only `query` (optional date filters),
        // and expose no `limit`.
        let search_params = &tools[1]["function"]["parameters"];
        assert_eq!(search_params["additionalProperties"], false);
        assert_eq!(search_params["required"], serde_json::json!(["query"]));
        let search_props = search_params["properties"].as_object().unwrap();
        assert!(!search_props.contains_key("limit"));
        assert!(parse::<SearchChatHistoryArgs>(r#"{"query":"ankle injury"}"#).is_ok());
        assert!(parse::<SearchChatHistoryArgs>(
            r#"{"query":"ankle injury","from_date":null,"to_date":null}"#
        )
        .is_ok());
        assert!(parse::<SearchChatHistoryArgs>(
            r#"{"query":"ankle injury","from_date":null,"to_date":null,"limit":1}"#
        )
        .is_err());
        let kinds = tools[0]["function"]["parameters"]["properties"]["request"]["anyOf"]
            .as_array()
            .unwrap();
        for kind in kinds {
            let properties = kind["properties"].as_object().unwrap();
            let names: Vec<&String> = properties.keys().collect();
            let required: Vec<&str> = kind["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(names, required, "every field is required, in schema order");
            for (name, schema) in properties.iter().filter(|(name, _)| *name != "kind") {
                assert!(
                    schema["description"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty()),
                    "{name} needs a description"
                );
            }
        }
    }
}
