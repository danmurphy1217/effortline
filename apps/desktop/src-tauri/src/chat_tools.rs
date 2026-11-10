//! The chat's tools (M1-8): the core read toolset with typed, closed JSON arguments and
//! results for the model. Source IDs become short per-turn aliases (A1, A2, ...), and Rust maps
//! them back to cite the activities an answer used. Dates are UTC calendar days.

use effortline_core::fit_import::Sport;
use effortline_core::library::ActivityLibrary;
use effortline_core::toolset::{
    compute, find_activities, read_activity, ActivityFilter, ActivityRow, Computed, Measure,
    MeasureValue, ToolError,
};
use serde::{Deserialize, Serialize};

pub(super) const FIND_ACTIVITIES: &str = "find_activities";
pub(super) const READ_ACTIVITY: &str = "read_activity";
pub(super) const COMPUTE: &str = "compute";
const FIND_DESCRIPTION: &str = include_str!("../prompts/chat-tool-find-activities.md");
const READ_DESCRIPTION: &str = include_str!("../prompts/chat-tool-read-activity.md");
const COMPUTE_DESCRIPTION: &str = include_str!("../prompts/chat-tool-compute.md");
const DEFAULT_FIND_LIMIT: usize = 20;
const DEFAULT_READ_SAMPLES: usize = 50;
const DAY_MS: i64 = 86_400_000;
const METERS_PER_MILE: f64 = 1_609.344;

/// Every tool description, for a hash in evaluation reports.
#[cfg(test)]
pub(super) const TOOL_DESCRIPTIONS: [&str; 3] =
    [FIND_DESCRIPTION, READ_DESCRIPTION, COMPUTE_DESCRIPTION];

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
    Other,
}

impl SportArg {
    const NAMES: [&'static str; 8] = [
        "running",
        "cycling",
        "swimming",
        "walking",
        "hiking",
        "rowing",
        "cross_country_skiing",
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
        Sport::Other => "other",
        Sport::Unknown => "unknown",
    }
}

/// The filter fields shared by `find_activities` and `compute`. Dates are inclusive. Each
/// argument type lists them itself, because serde does not reject unknown fields through
/// `flatten`.
struct FilterArgs<'a> {
    sport: Option<SportArg>,
    last_days: Option<u32>,
    min_km: Option<f64>,
    max_km: Option<f64>,
    min_minutes: Option<f64>,
    max_minutes: Option<f64>,
    from: Option<&'a str>,
    to: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FindArgs {
    sport: Option<SportArg>,
    last_days: Option<u32>,
    from: Option<String>,
    to: Option<String>,
    min_km: Option<f64>,
    max_km: Option<f64>,
    min_minutes: Option<f64>,
    max_minutes: Option<f64>,
    limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    activity: String,
    max_samples: Option<usize>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MeasureArg {
    Count,
    TotalDistance,
    TotalDuration,
    LongestDistance,
    LongestDuration,
    MedianPace,
    MedianHeartRate,
    TotalElevationGain,
}

impl MeasureArg {
    const NAMES: [&'static str; 8] = [
        "count",
        "total_distance",
        "total_duration",
        "longest_distance",
        "longest_duration",
        "median_pace",
        "median_heart_rate",
        "total_elevation_gain",
    ];

    fn measure(self) -> Measure {
        match self {
            Self::Count => Measure::Count,
            Self::TotalDistance => Measure::TotalDistance,
            Self::TotalDuration => Measure::TotalDuration,
            Self::LongestDistance => Measure::LongestDistance,
            Self::LongestDuration => Measure::LongestDuration,
            Self::MedianPace => Measure::MedianPace,
            Self::MedianHeartRate => Measure::MedianHeartRate,
            Self::TotalElevationGain => Measure::TotalElevationGain,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ComputeArgs {
    measure: MeasureArg,
    sport: Option<SportArg>,
    last_days: Option<u32>,
    from: Option<String>,
    to: Option<String>,
    min_km: Option<f64>,
    max_km: Option<f64>,
    min_minutes: Option<f64>,
    max_minutes: Option<f64>,
    /// An optional second period with the same other filters, to compare against.
    compare_from: Option<String>,
    compare_to: Option<String>,
    /// Compare with the period of the same length just before the selection.
    compare_with_previous: Option<bool>,
}

#[derive(Serialize)]
struct ActivityResult {
    id: String,
    sport: &'static str,
    date: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    heart_rate_coverage: f64,
    altitude_coverage: f64,
}

#[derive(Serialize)]
struct FindResult {
    matching: usize,
    activities: Vec<ActivityResult>,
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
struct ReadResult {
    activity: ActivityResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    elevation_gain_m: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate_bpm: Option<f64>,
    samples: Vec<SampleResult>,
}

#[derive(Serialize)]
struct PeriodResult {
    /// The measure in `unit`, or absent when no activity had the data.
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<f64>,
    /// Median pace as minutes and seconds per kilometer and per mile, or per 100 m for swims.
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    /// For a longest measure, the activity that set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    longest: Option<LongestResult>,
    activities: usize,
    missing: usize,
}

#[derive(Serialize)]
struct LongestResult {
    id: String,
    date: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
}

#[derive(Serialize)]
struct ComputeResult {
    measure: &'static str,
    unit: &'static str,
    selection: PeriodResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    comparison: Option<PeriodResult>,
    analysis_version: u32,
}

/// The result of one tool call: text for the model, and the source IDs it rests on.
pub(super) struct ToolCallOutcome {
    pub(super) ok: bool,
    pub(super) text: String,
    pub(super) citations: Vec<String>,
    /// True for `compute` and `read_activity`, whose citations back a measured claim.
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

/// Source IDs in the order the model first saw them. `A1` is the first. They last for a turn.
#[derive(Default)]
pub(super) struct Aliases(Vec<String>);

/// The tools over one library, with the turn's aliases and date.
pub(super) struct LibraryTools<'a> {
    library: &'a ActivityLibrary,
    aliases: Aliases,
    /// The start of today (UTC) in Unix milliseconds, for `last_days`.
    today_start_ms: Option<i64>,
}

impl<'a> LibraryTools<'a> {
    pub(super) fn new(library: &'a ActivityLibrary, aliases: Aliases, today: &str) -> Self {
        Self {
            library,
            aliases,
            today_start_ms: parse_date(today),
        }
    }

    pub(super) fn into_aliases(self) -> Aliases {
        self.aliases
    }

    fn alias(&mut self, source_id: &str) -> String {
        let aliases = &mut self.aliases.0;
        let index = match aliases.iter().position(|known| known == source_id) {
            Some(index) => index,
            None => {
                aliases.push(source_id.to_owned());
                aliases.len() - 1
            }
        };
        format!("A{}", index + 1)
    }

    fn source_id(&self, alias: &str) -> Option<&str> {
        let index: usize = alias.strip_prefix('A')?.parse().ok()?;
        self.aliases
            .0
            .get(index.checked_sub(1)?)
            .map(String::as_str)
    }

    /// Run one tool by name with the model's JSON arguments.
    pub(super) fn call(&mut self, name: &str, arguments: &str) -> ToolCallOutcome {
        let arguments = if arguments.trim().is_empty() {
            "{}"
        } else {
            arguments
        };
        let result = match name {
            FIND_ACTIVITIES => parse(arguments).and_then(|args| self.find(args)),
            READ_ACTIVITY => parse(arguments).and_then(|args| self.read(args)),
            COMPUTE => parse(arguments).and_then(|args| self.compute(args)),
            _ => Err(format!("There is no tool named {name}.")),
        };
        result.unwrap_or_else(ToolCallOutcome::error)
    }

    fn row(&mut self, row: &ActivityRow) -> ActivityResult {
        ActivityResult {
            id: self.alias(&row.source_id),
            sport: sport_name(row.sport),
            date: date_string(row.start_unix_ms),
            minutes: round(row.duration_seconds as f64 / 60.0, 1),
            km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
            heart_rate_coverage: round(row.heart_rate_coverage, 2),
            altitude_coverage: round(row.altitude_coverage, 2),
        }
    }

    fn find(&mut self, args: FindArgs) -> Result<ToolCallOutcome, String> {
        let filter = filter(
            self.today_start_ms,
            &FilterArgs {
                sport: args.sport,
                last_days: args.last_days,
                min_km: args.min_km,
                max_km: args.max_km,
                min_minutes: args.min_minutes,
                max_minutes: args.max_minutes,
                from: args.from.as_deref(),
                to: args.to.as_deref(),
            },
        )?;
        let found = find_activities(
            self.library,
            &filter,
            args.limit.unwrap_or(DEFAULT_FIND_LIMIT),
        )
        .map_err(tool_error)?;
        let citations = found
            .activities
            .iter()
            .map(|row| row.source_id.clone())
            .collect();
        let activities = found.activities.iter().map(|row| self.row(row)).collect();
        outcome(
            &FindResult {
                matching: found.matching,
                activities,
            },
            citations,
            false,
        )
    }

    fn read(&mut self, args: ReadArgs) -> Result<ToolCallOutcome, String> {
        let source_id = self
            .source_id(&args.activity)
            .ok_or_else(|| {
                format!(
                    "Unknown activity {}. Use an id from find_activities.",
                    args.activity
                )
            })?
            .to_owned();
        let detail = read_activity(
            self.library,
            &source_id,
            args.max_samples.unwrap_or(DEFAULT_READ_SAMPLES),
        )
        .map_err(tool_error)?;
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
        let activity = self.row(&detail.activity);
        outcome(
            &ReadResult {
                activity,
                elevation_gain_m: detail.elevation_gain_m.map(|meters| round(meters, 0)),
                median_heart_rate_bpm: detail.median_heart_rate_bpm.map(|bpm| round(bpm, 0)),
                samples,
            },
            vec![source_id],
            true,
        )
    }

    fn compute(&mut self, args: ComputeArgs) -> Result<ToolCallOutcome, String> {
        let period_filter = |last_days: Option<u32>, from: Option<&str>, to: Option<&str>| {
            filter(
                self.today_start_ms,
                &FilterArgs {
                    sport: args.sport,
                    last_days,
                    min_km: args.min_km,
                    max_km: args.max_km,
                    min_minutes: args.min_minutes,
                    max_minutes: args.max_minutes,
                    from,
                    to,
                },
            )
        };
        let selection = period_filter(args.last_days, args.from.as_deref(), args.to.as_deref())?;
        let comparison = if args.compare_with_previous == Some(true) {
            if args.compare_from.is_some() || args.compare_to.is_some() {
                return Err(
                    "Use compare_with_previous or compare_from and compare_to, not both.".into(),
                );
            }
            Some(previous_period(&selection)?)
        } else if args.compare_from.is_some() || args.compare_to.is_some() {
            Some(period_filter(
                None,
                args.compare_from.as_deref(),
                args.compare_to.as_deref(),
            )?)
        } else {
            None
        };
        let measure = args.measure.measure();
        let computed: Computed =
            compute(self.library, measure, &selection, comparison.as_ref()).map_err(tool_error)?;
        let mut citations = computed.selection.citations.clone();
        if let Some(comparison) = &computed.comparison {
            citations.extend(comparison.citations.iter().cloned());
        }
        let (name, unit) = measure_name(measure);
        let swims = args.sport == Some(SportArg::Swimming);
        let selection_result = self.period(measure, swims, &computed.selection);
        let comparison_result = computed
            .comparison
            .as_ref()
            .map(|value| self.period(measure, swims, value));
        outcome(
            &ComputeResult {
                measure: name,
                unit,
                selection: selection_result,
                comparison: comparison_result,
                analysis_version: computed.analysis_version,
            },
            citations,
            true,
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

/// The period of the same length just before a selection, with the same other filters.
fn previous_period(selection: &ActivityFilter) -> Result<ActivityFilter, String> {
    let (Some(from), Some(to)) = (selection.from_unix_ms, selection.to_unix_ms) else {
        return Err("compare_with_previous needs last_days, or from and to.".into());
    };
    Ok(ActivityFilter {
        from_unix_ms: Some(from - (to - from)),
        to_unix_ms: Some(from),
        ..selection.clone()
    })
}

fn filter(today_start_ms: Option<i64>, args: &FilterArgs<'_>) -> Result<ActivityFilter, String> {
    let day = |text: &str| {
        parse_date(text).ok_or_else(|| format!("Invalid date {text}; use YYYY-MM-DD."))
    };
    let minutes = |value: Option<f64>| -> Result<Option<u64>, String> {
        value
            .map(|minutes| {
                (minutes.is_finite() && minutes >= 0.0)
                    .then(|| (minutes * 60.0).round() as u64)
                    .ok_or_else(|| "Minutes must be zero or more.".to_owned())
            })
            .transpose()
    };
    let (from_unix_ms, to_unix_ms) = match args.last_days {
        Some(_) if args.from.is_some() || args.to.is_some() => {
            return Err("Use last_days or from and to, not both. For an earlier period, give its from and to dates, or set compare_with_previous to also get the period just before.".into())
        }
        Some(days) if !(1..=3650).contains(&days) => {
            return Err("last_days must be from 1 to 3650.".into())
        }
        Some(days) => {
            let today = today_start_ms.ok_or("Today's date is unavailable; use from and to.")?;
            (
                Some(today - (i64::from(days) - 1) * DAY_MS),
                Some(today + DAY_MS),
            )
        }
        None => (
            args.from.map(day).transpose()?,
            args.to
                .map(|text| day(text).map(|start| start + DAY_MS))
                .transpose()?,
        ),
    };
    Ok(ActivityFilter {
        sport: args.sport.map(SportArg::sport),
        from_unix_ms,
        to_unix_ms,
        min_distance_m: args.min_km.map(|km| km * 1000.0),
        max_distance_m: args.max_km.map(|km| km * 1000.0),
        min_duration_seconds: minutes(args.min_minutes)?,
        max_duration_seconds: minutes(args.max_minutes)?,
    })
}

fn measure_name(measure: Measure) -> (&'static str, &'static str) {
    match measure {
        Measure::Count => ("count", "activities"),
        Measure::TotalDistance => ("total_distance", "km"),
        Measure::TotalDuration => ("total_duration", "minutes"),
        Measure::LongestDistance => ("longest_distance", "km"),
        Measure::LongestDuration => ("longest_duration", "minutes"),
        Measure::MedianPace => ("median_pace", "seconds per km"),
        Measure::MedianHeartRate => ("median_heart_rate", "bpm"),
        Measure::TotalElevationGain => ("total_elevation_gain", "m"),
    }
}

impl LibraryTools<'_> {
    fn period(&mut self, measure: Measure, swims: bool, value: &MeasureValue) -> PeriodResult {
        let shown = value.value.map(|raw| match measure {
            Measure::TotalDistance | Measure::LongestDistance => round(raw / 1000.0, 2),
            Measure::TotalDuration | Measure::LongestDuration => round(raw / 60.0, 1),
            Measure::MedianPace | Measure::MedianHeartRate | Measure::TotalElevationGain => {
                round(raw, 0)
            }
            Measure::Count => raw,
        });
        PeriodResult {
            value: shown,
            pace: (measure == Measure::MedianPace)
                .then(|| {
                    value.value.map(|seconds_per_km| {
                        if swims {
                            pace_string(seconds_per_km / 10.0, "per 100 m")
                        } else {
                            format!(
                                "{} ({})",
                                pace_string(seconds_per_km, "per km"),
                                pace_string(seconds_per_km * METERS_PER_MILE / 1000.0, "per mile")
                            )
                        }
                    })
                })
                .flatten(),
            longest: value.longest.as_ref().map(|row| LongestResult {
                id: self.alias(&row.source_id),
                date: date_string(row.start_unix_ms),
                minutes: round(row.duration_seconds as f64 / 60.0, 1),
                km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
            }),
            activities: value.used,
            missing: value.missing,
        }
    }
}

/// The tools in the OpenAI-style shape that llama.cpp renders into the model's chat format.
/// Parameters stay flat: small models handle nested objects poorly.
pub(super) fn tools_json() -> String {
    let filter = serde_json::json!({
        "sport": {"type": "string", "enum": SportArg::NAMES},
        "last_days": {"type": "integer", "minimum": 1, "maximum": 3650, "description": "Only the last N days, counting today. Use instead of from and to."},
        "from": {"type": "string", "description": "First day, YYYY-MM-DD."},
        "to": {"type": "string", "description": "Last day, YYYY-MM-DD."},
        "min_km": {"type": "number"},
        "max_km": {"type": "number"},
        "min_minutes": {"type": "number"},
        "max_minutes": {"type": "number"},
    });
    let with = |extra: serde_json::Value| {
        let mut properties = filter.clone();
        if let (Some(target), Some(extra)) = (properties.as_object_mut(), extra.as_object()) {
            target.extend(extra.clone());
        }
        properties
    };
    let tool = |name: &str, description: &str, properties: serde_json::Value, required: &[&str]| {
        serde_json::json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description.trim(),
                "parameters": {
                    "type": "object",
                    "properties": properties,
                    "required": required,
                    "additionalProperties": false,
                },
            },
        })
    };
    serde_json::json!([
        tool(
            FIND_ACTIVITIES,
            FIND_DESCRIPTION,
            with(serde_json::json!({"limit": {"type": "integer", "minimum": 1, "maximum": 50}})),
            &[],
        ),
        tool(
            READ_ACTIVITY,
            READ_DESCRIPTION,
            serde_json::json!({
                "activity": {"type": "string", "description": "An id such as A1 from find_activities."},
                "max_samples": {"type": "integer", "minimum": 2, "maximum": 200},
            }),
            &["activity"],
        ),
        tool(
            COMPUTE,
            COMPUTE_DESCRIPTION,
            with(serde_json::json!({
                "measure": {"type": "string", "enum": MeasureArg::NAMES},
                "compare_from": {"type": "string", "description": "First day of a second period to compare, YYYY-MM-DD."},
                "compare_to": {"type": "string", "description": "Last day of the second period, YYYY-MM-DD."},
                "compare_with_previous": {"type": "boolean", "description": "Also compute the period of the same length just before, to see a change."},
            })),
            &["measure"],
        ),
    ])
    .to_string()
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

/// Start of a UTC day in Unix milliseconds, from YYYY-MM-DD.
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
    fn dates_round_trip_and_reject_impossible_days() {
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
        assert_eq!(pace_string(325.4, "per km"), "5:25 per km");
    }

    #[test]
    fn last_days_count_back_from_today_and_the_previous_period_matches_its_length() {
        let today = parse_date("2026-03-01");
        let args = FilterArgs {
            sport: None,
            last_days: Some(28),
            min_km: None,
            max_km: None,
            min_minutes: None,
            max_minutes: None,
            from: None,
            to: None,
        };
        let window = filter(today, &args).unwrap();
        assert_eq!(
            window.from_unix_ms.map(date_string).as_deref(),
            Some("2026-02-02")
        );
        assert_eq!(
            window.to_unix_ms.map(date_string).as_deref(),
            Some("2026-03-02"),
            "today is included"
        );
        let previous = previous_period(&window).unwrap();
        assert_eq!(
            previous.from_unix_ms.map(date_string).as_deref(),
            Some("2026-01-05")
        );
        assert_eq!(previous.to_unix_ms, window.from_unix_ms);
        assert!(previous_period(&ActivityFilter::default()).is_err());
        assert!(filter(None, &args).is_err(), "no silent date fallback");
        let both = FilterArgs {
            from: Some("2026-01-01"),
            ..args
        };
        assert!(filter(today, &both).is_err());
    }

    #[test]
    fn arguments_are_closed_and_typed() {
        assert!(parse::<FindArgs>(r#"{"sport":"cycling","limit":5}"#).is_ok());
        assert!(parse::<FindArgs>(r#"{"sport":"curling"}"#).is_err());
        assert!(parse::<FindArgs>(r#"{"surprise":true}"#).is_err());
        assert!(
            parse::<ReadArgs>(r#"{"max_samples":5}"#).is_err(),
            "activity is required"
        );
        assert!(
            parse::<ComputeArgs>(r#"{"measure":"total_distance","from":"2026-02-01"}"#).is_ok()
        );
        assert!(parse::<ComputeArgs>(r#"{"measure":"vo2max"}"#).is_err());
        let tools: serde_json::Value = serde_json::from_str(&tools_json()).unwrap();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [FIND_ACTIVITIES, READ_ACTIVITY, COMPUTE]);
    }
}
