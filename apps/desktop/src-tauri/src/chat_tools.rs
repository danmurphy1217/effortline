//! The chat's tools (M1-8): the core read toolset with typed, closed JSON arguments and
//! results for the model. Source IDs become short per-turn aliases (A1, A2, ...), and Rust maps
//! them back to cite the activities an answer used. Dates are UTC calendar days.

use effortline_core::fit_import::Sport;
use effortline_core::library::ActivityLibrary;
use effortline_core::toolset::{
    change, compute, compute_grouped, find_activities, read_activity, summarize_training,
    ActivityFilter, ActivityRow, Change, Computed, GroupKey, Grouping, Measure, MeasureValue,
    PeriodSummary, ToolError,
};
use serde::{Deserialize, Serialize};

pub(super) const FIND_ACTIVITIES: &str = "find_activities";
pub(super) const READ_ACTIVITY: &str = "read_activity";
pub(super) const COMPUTE_MEASURE: &str = "compute_measure";
pub(super) const SUMMARIZE_TRAINING: &str = "summarize_training";
const FIND_DESCRIPTION: &str = include_str!("../prompts/chat-tool-find-activities.md");
const READ_DESCRIPTION: &str = include_str!("../prompts/chat-tool-read-activity.md");
const COMPUTE_DESCRIPTION: &str = include_str!("../prompts/chat-tool-compute-measure.md");
const SUMMARY_DESCRIPTION: &str = include_str!("../prompts/chat-tool-summarize-training.md");
const DEFAULT_SUMMARY_WEEKS: u32 = 4;
// Small defaults keep tool results compact for a small model's context; the model can ask for more.
const DEFAULT_FIND_LIMIT: usize = 10;
const DEFAULT_READ_SAMPLES: usize = 20;
const DAY_MS: i64 = 86_400_000;
const METERS_PER_MILE: f64 = 1_609.344;

/// Every tool description, for a hash in evaluation reports.
#[cfg(test)]
pub(super) const TOOL_DESCRIPTIONS: [&str; 4] = [
    FIND_DESCRIPTION,
    READ_DESCRIPTION,
    COMPUTE_DESCRIPTION,
    SUMMARY_DESCRIPTION,
];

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

/// The filter fields shared by `find_activities` and `compute_measure`. Dates are inclusive. Each
/// argument type lists them itself, because serde does not reject unknown fields through
/// `flatten`.
struct FilterArgs<'a> {
    sport: Option<SportArg>,
    last_days: Option<u32>,
    days_ago: Option<u32>,
    months_ago: Option<u32>,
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
    days_ago: Option<u32>,
    months_ago: Option<u32>,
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
    /// Without an id, the tool reads the latest activity, of `sport` when given.
    activity_id: Option<String>,
    sport: Option<SportArg>,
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
    days_ago: Option<u32>,
    months_ago: Option<u32>,
    from: Option<String>,
    to: Option<String>,
    min_km: Option<f64>,
    max_km: Option<f64>,
    min_minutes: Option<f64>,
    max_minutes: Option<f64>,
    /// Compare with the period of the same length just before the selection.
    compare_with_previous: Option<bool>,
    /// Also give the measure for each group.
    group_by: Option<GroupArg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GroupArg {
    Sport,
    Device,
    Week,
    Month,
}

impl GroupArg {
    const NAMES: [&'static str; 4] = ["sport", "device", "week", "month"];

    fn grouping(self) -> Grouping {
        match self {
            Self::Sport => Grouping::Sport,
            Self::Device => Grouping::Device,
            Self::Week => Grouping::Week,
            Self::Month => Grouping::Month,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SummaryArgs {
    weeks: Option<u32>,
    to: Option<String>,
    sport: Option<SportArg>,
}

#[derive(Serialize)]
struct SummaryResult {
    recent: PeriodSummaryResult,
    /// The weeks before, in brief: each sport's change from them is under `recent`.
    previous: PreviousResult,
    /// Recording devices over both periods, so a device change shows.
    devices: Vec<DeviceResult>,
    saved_activities: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_activity: Option<String>,
    /// The newest saved activity, when the summarized weeks have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_activity: Option<ActivityResult>,
    analysis_version: u32,
}

#[derive(Serialize)]
struct PeriodSummaryResult {
    from: String,
    to: String,
    sports: Vec<SportSummaryResult>,
    weeks: Vec<WeekResult>,
}

#[derive(Serialize)]
struct PreviousResult {
    from: String,
    to: String,
    activities: usize,
}

#[derive(Serialize)]
struct SportSummaryResult {
    sport: &'static str,
    activities: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    longest: Option<LongestResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
    activities_without_heart_rate: usize,
    /// For the recent weeks, the change from the same sport in the weeks before.
    #[serde(skip_serializing_if = "Option::is_none")]
    change_from_previous: Option<SportChangeResult>,
}

#[derive(Serialize)]
struct SportChangeResult {
    activities: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    minutes: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    median_heart_rate: Option<f64>,
}

#[derive(Serialize)]
struct WeekResult {
    from: String,
    activities: usize,
    km: f64,
    minutes: f64,
}

#[derive(Serialize)]
struct DeviceResult {
    device: String,
    first: String,
    last: String,
    activities: usize,
}

#[derive(Serialize)]
struct ActivityResult {
    id: String,
    sport: &'static str,
    date: String,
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
}

#[derive(Serialize)]
struct FindResult {
    matching: usize,
    activities: Vec<ActivityResult>,
    /// Set when more activities match than are listed.
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// Set when none match in the period: the newest match before it.
    #[serde(skip_serializing_if = "Option::is_none")]
    latest_before_period: Option<ActivityResult>,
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
    activities_used: usize,
    activities_without_data: usize,
}

#[derive(Serialize)]
struct LongestResult {
    id: String,
    date: String,
    minutes: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    km: Option<f64>,
}

/// After minus before, computed by Rust so the model does no arithmetic.
#[derive(Serialize)]
struct ChangeResult {
    /// In the measure's unit.
    difference: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    percent: Option<f64>,
    /// For pace, the change in words, such as "0:20 per km faster".
    #[serde(skip_serializing_if = "Option::is_none")]
    pace: Option<String>,
}

#[derive(Serialize)]
struct GroupResult {
    group: String,
    #[serde(flatten)]
    period: PeriodResult,
    /// Percent of the selection's total, for counts and totals.
    #[serde(skip_serializing_if = "Option::is_none")]
    share_percent: Option<f64>,
    /// The same group in the period before, when compare_with_previous is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    previous: Option<PeriodResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    change: Option<ChangeResult>,
}

#[derive(Serialize)]
struct ComputeResult {
    measure: &'static str,
    unit: &'static str,
    /// The dates the selection covers, so the model can see what it asked for.
    period: String,
    selection: PeriodResult,
    #[serde(skip_serializing_if = "Option::is_none")]
    comparison: Option<PeriodResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    change: Option<ChangeResult>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<GroupResult>,
    analysis_version: u32,
}

/// The result of one tool call: text for the model, and the source IDs it rests on.
pub(super) struct ToolCallOutcome {
    pub(super) ok: bool,
    pub(super) text: String,
    pub(super) citations: Vec<String>,
    /// True for `compute_measure` and `read_activity`, whose citations back a measured claim.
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
            COMPUTE_MEASURE => parse(arguments).and_then(|args| self.compute(args)),
            SUMMARIZE_TRAINING => parse(arguments).and_then(|args| self.summarize(args)),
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
            pace: row
                .distance_m
                .filter(|meters| *meters > 0.0 && row.sport != Sport::Cycling)
                .map(|meters| {
                    pace_text(
                        row.duration_seconds as f64 / (meters / 1000.0),
                        row.sport == Sport::Swimming,
                    )
                }),
            heart_rate_coverage: round(row.heart_rate_coverage, 2),
            altitude_coverage: round(row.altitude_coverage, 2),
            device: row.device.map(device_name),
        }
    }

    fn find(&mut self, args: FindArgs) -> Result<ToolCallOutcome, String> {
        let filter = filter(
            self.today_start_ms,
            &FilterArgs {
                sport: args.sport,
                last_days: args.last_days,
                days_ago: args.days_ago,
                months_ago: args.months_ago,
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
            .chain(&found.latest_before_period)
            .map(|row| row.source_id.clone())
            .collect();
        let activities: Vec<ActivityResult> =
            found.activities.iter().map(|row| self.row(row)).collect();
        let note = (found.matching > activities.len()).then(|| {
            format!(
                "Showing the newest {} of {}. Narrow the filters, or raise limit up to 50. \
                 compute_measure covers every match.",
                activities.len(),
                found.matching
            )
        });
        outcome(
            &FindResult {
                matching: found.matching,
                activities,
                note,
                latest_before_period: found.latest_before_period.as_ref().map(|row| self.row(row)),
            },
            citations,
            false,
        )
    }

    fn read(&mut self, args: ReadArgs) -> Result<ToolCallOutcome, String> {
        let source_id = match &args.activity_id {
            Some(alias) => self
                .source_id(alias)
                .ok_or_else(|| {
                    format!(
                        "Unknown activity_id {alias}. Use an id such as A1 from find_activities."
                    )
                })?
                .to_owned(),
            None => {
                let latest = filter(
                    self.today_start_ms,
                    &FilterArgs {
                        sport: args.sport,
                        last_days: None,
                        days_ago: None,
                        months_ago: None,
                        min_km: None,
                        max_km: None,
                        min_minutes: None,
                        max_minutes: None,
                        from: None,
                        to: None,
                    },
                )?;
                find_activities(self.library, &latest, 1)
                    .map_err(tool_error)?
                    .activities
                    .into_iter()
                    .next()
                    .map(|row| row.source_id)
                    .ok_or("No saved activities match.")?
            }
        };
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
        let selection = filter(
            self.today_start_ms,
            &FilterArgs {
                sport: args.sport,
                last_days: args.last_days,
                days_ago: args.days_ago,
                months_ago: args.months_ago,
                min_km: args.min_km,
                max_km: args.max_km,
                min_minutes: args.min_minutes,
                max_minutes: args.max_minutes,
                from: args.from.as_deref(),
                to: args.to.as_deref(),
            },
        )?;
        let comparison = if args.compare_with_previous == Some(true) {
            Some(previous_period(&selection)?)
        } else {
            None
        };
        let period = period_text(&selection);
        let measure = args.measure.measure();
        let computed: Computed =
            compute(self.library, measure, &selection, comparison.as_ref()).map_err(tool_error)?;
        let (split, previous_split) = match args.group_by {
            Some(group) => (
                compute_grouped(self.library, measure, &selection, group.grouping())
                    .map_err(tool_error)?,
                match &comparison {
                    Some(before) => {
                        compute_grouped(self.library, measure, before, group.grouping())
                            .map_err(tool_error)?
                    }
                    None => Vec::new(),
                },
            ),
            None => (Vec::new(), Vec::new()),
        };
        let mut citations = computed.selection.citations.clone();
        if let Some(comparison) = &computed.comparison {
            citations.extend(comparison.citations.iter().cloned());
        }
        for part in split.iter().chain(&previous_split) {
            citations.extend(part.value.citations.iter().cloned());
        }
        let (name, unit) = measure_name(measure);
        let swims = args.sport == Some(SportArg::Swimming);
        let selection_result = self.period(measure, swims, &computed.selection);
        let comparison_result = computed
            .comparison
            .as_ref()
            .map(|value| self.period(measure, swims, value));
        let overall_change = computed
            .comparison
            .as_ref()
            .and_then(|before| change(&computed.selection, before))
            .map(|difference| change_result(measure, swims, difference));
        let groups = split
            .iter()
            .map(|part| {
                let swims = swims || part.key == GroupKey::Sport(Sport::Swimming);
                let before = previous_split.iter().find(|other| other.key == part.key);
                GroupResult {
                    group: group_label(part.key),
                    period: self.period(measure, swims, &part.value),
                    share_percent: part.share_percent.map(|percent| round(percent, 1)),
                    previous: before.map(|other| self.period(measure, swims, &other.value)),
                    change: before
                        .and_then(|other| change(&part.value, &other.value))
                        .map(|difference| change_result(measure, swims, difference)),
                }
            })
            .collect();
        outcome(
            &ComputeResult {
                measure: name,
                unit,
                period,
                selection: selection_result,
                comparison: comparison_result,
                change: overall_change,
                groups,
                analysis_version: computed.analysis_version,
            },
            citations,
            true,
        )
    }
}

impl LibraryTools<'_> {
    fn summarize(&mut self, args: SummaryArgs) -> Result<ToolCallOutcome, String> {
        let end = match args.to.as_deref() {
            Some(text) => {
                parse_date(text).ok_or_else(|| format!("Invalid date {text}; use YYYY-MM-DD."))?
            }
            None => self
                .today_start_ms
                .ok_or("Today's date is unavailable; give to.")?,
        };
        let summary = summarize_training(
            self.library,
            end + DAY_MS,
            args.weeks.unwrap_or(DEFAULT_SUMMARY_WEEKS),
            args.sport.map(SportArg::sport),
        )
        .map_err(tool_error)?;
        let mut citations = summary.recent.citations.clone();
        citations.extend(summary.previous.citations.iter().cloned());
        let result = SummaryResult {
            recent: self.period_summary(&summary.recent, Some(&summary.previous)),
            previous: PreviousResult {
                from: date_string(summary.previous.from_unix_ms),
                to: date_string(summary.previous.to_unix_ms - 1),
                activities: summary.previous.citations.len(),
            },
            devices: summary
                .devices
                .iter()
                .map(|used| DeviceResult {
                    device: used
                        .device
                        .map(device_name)
                        .unwrap_or_else(|| "not recorded".into()),
                    first: date_string(used.first_unix_ms),
                    last: date_string(used.last_unix_ms),
                    activities: used.activities,
                })
                .collect(),
            saved_activities: summary.saved_activities,
            first_activity: summary.first_activity_unix_ms.map(date_string),
            latest_activity: summary.latest_activity.as_ref().map(|row| self.row(row)),
            analysis_version: summary.analysis_version,
        };
        outcome(&result, citations, true)
    }

    fn period_summary(
        &mut self,
        period: &PeriodSummary,
        before: Option<&PeriodSummary>,
    ) -> PeriodSummaryResult {
        PeriodSummaryResult {
            from: date_string(period.from_unix_ms),
            to: date_string(period.to_unix_ms - 1),
            sports: period
                .sports
                .iter()
                .map(|part| SportSummaryResult {
                    sport: sport_name(part.sport),
                    activities: part.activities,
                    km: part.distance.value.map(|meters| round(meters / 1000.0, 1)),
                    minutes: part.duration.value.map(|seconds| round(seconds / 60.0, 0)),
                    longest: part
                        .longest_distance
                        .longest
                        .as_ref()
                        .map(|row| self.longest(row)),
                    pace: part
                        .median_pace
                        .value
                        .map(|seconds| pace_text(seconds, part.sport == Sport::Swimming)),
                    median_heart_rate: part.median_heart_rate.value.map(|bpm| round(bpm, 0)),
                    activities_without_heart_rate: part.median_heart_rate.missing,
                    change_from_previous: before
                        .and_then(|before| before.sports.iter().find(|old| old.sport == part.sport))
                        .map(|old| SportChangeResult {
                            activities: part.activities as i64 - old.activities as i64,
                            km: change(&part.distance, &old.distance)
                                .map(|difference| round(difference.difference / 1000.0, 1)),
                            minutes: change(&part.duration, &old.duration)
                                .map(|difference| round(difference.difference / 60.0, 0)),
                            pace: change(&part.median_pace, &old.median_pace).map(|difference| {
                                pace_change_text(
                                    difference.difference,
                                    part.sport == Sport::Swimming,
                                )
                            }),
                            median_heart_rate: change(
                                &part.median_heart_rate,
                                &old.median_heart_rate,
                            )
                            .map(|difference| round(difference.difference, 0)),
                        }),
                })
                .collect(),
            weeks: period
                .weeks
                .iter()
                .map(|week| WeekResult {
                    from: date_string(week.from_unix_ms),
                    activities: week.activities,
                    km: round(week.distance_m / 1000.0, 1),
                    minutes: round(week.duration_seconds as f64 / 60.0, 0),
                })
                .collect(),
        }
    }

    fn longest(&mut self, row: &ActivityRow) -> LongestResult {
        LongestResult {
            id: self.alias(&row.source_id),
            date: date_string(row.start_unix_ms),
            minutes: round(row.duration_seconds as f64 / 60.0, 1),
            km: row.distance_m.map(|meters| round(meters / 1000.0, 2)),
        }
    }
}

/// The dates a selection covers, in words. `to` is exclusive in the filter and shown inclusive.
fn period_text(filter: &ActivityFilter) -> String {
    let last_day = |to: i64| date_string(to - 1);
    match (filter.from_unix_ms, filter.to_unix_ms) {
        (Some(from), Some(to)) => format!("{} to {}", date_string(from), last_day(to)),
        (Some(from), None) => format!("from {} on", date_string(from)),
        (None, Some(to)) => format!("all saved activities up to {}", last_day(to)),
        (None, None) => "all saved activities".into(),
    }
}

fn device_name(device: effortline_core::library::DeviceId) -> String {
    format!(
        "manufacturer {}, product {}",
        device.manufacturer, device.product
    )
}

/// A change in the units the results use.
fn change_result(measure: Measure, swims: bool, difference: Change) -> ChangeResult {
    let raw = difference.difference;
    let shown = match measure {
        Measure::TotalDistance | Measure::LongestDistance => round(raw / 1000.0, 2),
        Measure::TotalDuration | Measure::LongestDuration => round(raw / 60.0, 1),
        Measure::MedianPace | Measure::MedianHeartRate | Measure::TotalElevationGain => {
            round(raw, 0)
        }
        Measure::Count => raw,
    };
    ChangeResult {
        difference: shown,
        percent: difference.percent.map(|percent| round(percent, 1)),
        pace: (measure == Measure::MedianPace).then(|| pace_change_text(raw, swims)),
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

/// A group's name for the model.
fn group_label(key: GroupKey) -> String {
    match key {
        GroupKey::Sport(sport) => sport_name(sport).into(),
        GroupKey::Device(Some(device)) => device_name(device),
        GroupKey::Device(None) => "device not recorded".into(),
        GroupKey::Week { from_unix_ms } => format!(
            "{} to {}",
            date_string(from_unix_ms),
            date_string(from_unix_ms + 7 * DAY_MS - 1)
        ),
        GroupKey::Month { year, month } => format!("{year:04}-{month:02}"),
    }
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
    let today = || today_start_ms.ok_or("Today's date is unavailable; use from and to.");
    let (from_unix_ms, to_unix_ms) = if let Some(months) = args.months_ago {
        if args.last_days.is_some()
            || args.days_ago.is_some()
            || args.from.is_some()
            || args.to.is_some()
        {
            return Err("Use months_ago alone, without last_days, days_ago, from, or to.".into());
        }
        if months > 120 {
            return Err("months_ago must be from 0 to 120.".into());
        }
        let today = today()?;
        let (year, month, _) = civil_from_days(today.div_euclid(DAY_MS));
        let index = year * 12 + month - 1 - i64::from(months);
        let month_start = |index: i64| {
            days_from_civil(index.div_euclid(12), index.rem_euclid(12) + 1, 1) * DAY_MS
        };
        (
            Some(month_start(index)),
            Some(month_start(index + 1).min(today + DAY_MS)),
        )
    } else {
        match args.last_days {
            Some(_) if args.from.is_some() => {
                return Err("Use from or last_days, not both. For an earlier period, add days_ago to last_days; for a calendar month, use months_ago.".into())
            }
            Some(days) if !(1..=3650).contains(&days) => {
                return Err("last_days must be from 1 to 3650.".into())
            }
            Some(days) => {
                let end = match (args.to, args.days_ago) {
                    (Some(_), Some(_)) => return Err("Use to or days_ago, not both.".into()),
                    (Some(text), None) => day(text)?,
                    (None, Some(ago)) if ago > 3650 => {
                        return Err("days_ago must be from 0 to 3650.".into())
                    }
                    (None, Some(ago)) => today()? - i64::from(ago) * DAY_MS,
                    (None, None) => today()?,
                };
                (
                    Some(end - (i64::from(days) - 1) * DAY_MS),
                    Some(end + DAY_MS),
                )
            }
            None if args.days_ago.is_some() => {
                return Err("days_ago moves a last_days period back; give last_days too.".into())
            }
            None => (
                args.from.map(day).transpose()?,
                args.to
                    .map(|text| day(text).map(|start| start + DAY_MS))
                    .transpose()?,
            ),
        }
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
                .then(|| value.value.map(|seconds| pace_text(seconds, swims)))
                .flatten(),
            longest: value.longest.as_ref().map(|row| self.longest(row)),
            activities_used: value.used,
            activities_without_data: value.missing,
        }
    }
}

/// The tools in the OpenAI-style shape that llama.cpp renders into the model's chat format.
/// Parameters stay flat: small models handle nested objects poorly.
pub(super) fn tools_json() -> String {
    // Order matters. llama.cpp's tool-call grammar lets an optional argument be followed only by
    // arguments listed after it, and the model writes them in the order it sees. So list them as a
    // person states a question: what, which sport, which period, how to compare or split, then
    // distance and duration limits. `preserve_order` keeps this order in the JSON.
    let sport = serde_json::json!({
        "sport": {"type": "string", "enum": SportArg::NAMES, "description": "Only this sport. Omit it for every sport."},
    });
    let period = serde_json::json!({
        "last_days": {"type": "integer", "minimum": 1, "maximum": 3650, "description": "Only the last N days, counting today, such as 28 for the last four weeks."},
        "months_ago": {"type": "integer", "minimum": 0, "maximum": 120, "description": "A calendar month: 0 for this month, 1 for last month. Use it alone, without other dates."},
        "days_ago": {"type": "integer", "minimum": 0, "maximum": 3650, "description": "Moves the last_days period back this many days, such as 28 for the four weeks before the last four."},
        "from": {"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": "The first day to include, YYYY-MM-DD. Only for a date the athlete names."},
        "to": {"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": "The last day to include, YYYY-MM-DD. Only for a date the athlete names."},
    });
    let ranges = serde_json::json!({
        "min_km": {"type": "number", "minimum": 0, "description": "Only activities of at least this distance, in km."},
        "max_km": {"type": "number", "minimum": 0, "description": "Only activities of at most this distance, in km."},
        "min_minutes": {"type": "number", "minimum": 0, "description": "Only activities that lasted at least this many minutes."},
        "max_minutes": {"type": "number", "minimum": 0, "description": "Only activities that lasted at most this many minutes."},
    });
    let merge = |parts: &[&serde_json::Value]| {
        let mut properties = serde_json::Map::new();
        for part in parts {
            if let Some(part) = part.as_object() {
                properties.extend(part.clone());
            }
        }
        serde_json::Value::Object(properties)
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
            merge(&[
                &sport,
                &period,
                &ranges,
                &serde_json::json!({
                    "limit": {"type": "integer", "minimum": 1, "maximum": 50, "description": "The most activities to list, newest first. The default is 10."},
                }),
            ]),
            &[],
        ),
        tool(
            READ_ACTIVITY,
            READ_DESCRIPTION,
            serde_json::json!({
                "activity_id": {"type": "string", "description": "An activity id such as A1, from find_activities or compute_measure. Omit it to read the latest activity."},
                "sport": {"type": "string", "enum": SportArg::NAMES, "description": "Without activity_id, read the latest activity of this sport."},
                "max_samples": {"type": "integer", "minimum": 2, "maximum": 200, "description": "How many evenly spaced samples to return. The default is 20."},
            }),
            &[],
        ),
        tool(
            SUMMARIZE_TRAINING,
            SUMMARY_DESCRIPTION,
            merge(&[
                &sport,
                &serde_json::json!({
                    "weeks": {"type": "integer", "minimum": 1, "maximum": 52, "description": "How many recent weeks to summarize, also compared with the same number of weeks before. The default is 4."},
                    "to": {"type": "string", "pattern": "^[0-9]{4}-[0-9]{2}-[0-9]{2}$", "description": "The last day to include, YYYY-MM-DD. The default is today."},
                }),
            ]),
            &[],
        ),
        tool(
            COMPUTE_MEASURE,
            COMPUTE_DESCRIPTION,
            merge(&[
                &serde_json::json!({
                    "measure": {"type": "string", "enum": MeasureArg::NAMES, "description": "The measure to compute over the matching activities."},
                }),
                &sport,
                &period,
                &serde_json::json!({
                    "compare_with_previous": {"type": "boolean", "description": "Also compute the period of the same length just before, with the same filters, to show a change. It needs last_days, or from and to."},
                    "group_by": {"type": "string", "enum": GroupArg::NAMES, "description": "Also give the measure for each sport, recording device, week, or calendar month, with each group's share of the total when it adds up. With compare_with_previous, each group also gets its change."},
                }),
                &ranges,
            ]),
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
            days_ago: None,
            months_ago: None,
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
        assert_eq!(period_text(&window), "2026-02-02 to 2026-03-01");
        assert_eq!(
            period_text(&ActivityFilter {
                to_unix_ms: window.to_unix_ms,
                ..ActivityFilter::default()
            }),
            "all saved activities up to 2026-03-01",
            "a bare to shows that it covers all history"
        );
        let before = FilterArgs {
            to: Some("2026-02-01"),
            ..args
        };
        let earlier = filter(today, &before).unwrap();
        assert_eq!(
            (earlier.from_unix_ms, earlier.to_unix_ms),
            (previous.from_unix_ms, previous.to_unix_ms),
            "last_days counts back from to"
        );
        let shifted = filter(
            today,
            &FilterArgs {
                days_ago: Some(28),
                ..args
            },
        )
        .unwrap();
        assert_eq!(
            (shifted.from_unix_ms, shifted.to_unix_ms),
            (previous.from_unix_ms, previous.to_unix_ms),
            "days_ago 28 gives the four weeks before the last four"
        );
        let month = |months_ago| {
            filter(
                today,
                &FilterArgs {
                    last_days: None,
                    months_ago: Some(months_ago),
                    ..args
                },
            )
        };
        let last_month = month(1).unwrap();
        assert_eq!(
            (
                last_month.from_unix_ms.map(date_string),
                last_month.to_unix_ms.map(|to| date_string(to - 1))
            ),
            (Some("2026-02-01".into()), Some("2026-02-28".into())),
            "last month is February"
        );
        let january = month(2).unwrap();
        assert_eq!(
            january.from_unix_ms.map(date_string).as_deref(),
            Some("2026-01-01")
        );
        let this_month = month(0).unwrap();
        assert_eq!(
            this_month
                .to_unix_ms
                .map(|to| date_string(to - 1))
                .as_deref(),
            Some("2026-03-01"),
            "this month runs to today"
        );
        assert!(
            filter(
                today,
                &FilterArgs {
                    months_ago: Some(1),
                    ..args
                }
            )
            .is_err(),
            "months_ago stands alone"
        );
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
        assert!(parse::<ReadArgs>(r#"{"activity_id":"A1"}"#).is_ok());
        assert!(
            parse::<ReadArgs>(r#"{"sport":"running","max_samples":5}"#).is_ok(),
            "without an id, it reads the latest activity"
        );
        assert!(parse::<ReadArgs>(r#"{"sport":"curling"}"#).is_err());
        assert!(
            parse::<ComputeArgs>(r#"{"measure":"total_distance","from":"2026-02-01"}"#).is_ok()
        );
        assert!(parse::<ComputeArgs>(r#"{"measure":"vo2max"}"#).is_err());
        assert!(
            parse::<ComputeArgs>(r#"{"measure":"count","compare_from":"2026-01-01"}"#).is_err(),
            "one way to compare periods"
        );
        assert!(parse::<ComputeArgs>(r#"{"measure":"total_duration","group_by":"sport"}"#).is_ok());
        assert!(parse::<ComputeArgs>(r#"{"measure":"count","group_by":"weekday"}"#).is_err());
        assert_eq!(pace_change_text(-20.4, false), "0:20 per km faster");
        assert_eq!(pace_change_text(100.0, true), "0:10 per 100 m slower");
        assert_eq!(pace_change_text(0.3, false), "about the same pace");
        let tools: serde_json::Value = serde_json::from_str(&tools_json()).unwrap();
        let tools = tools.as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                FIND_ACTIVITIES,
                READ_ACTIVITY,
                SUMMARIZE_TRAINING,
                COMPUTE_MEASURE
            ]
        );
        assert!(parse::<SummaryArgs>(r#"{"weeks":8}"#).is_ok());
        assert!(parse::<SummaryArgs>(r#"{"sport":"running"}"#).is_ok());
        assert!(parse::<SummaryArgs>(r#"{"measure":"count"}"#).is_err());
        let compute_order: Vec<&String> = tools[3]["function"]["parameters"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect();
        assert_eq!(
            compute_order[..5],
            ["measure", "sport", "last_days", "months_ago", "days_ago"],
            "the grammar only allows later arguments, so the period follows the sport"
        );
        for tool in tools {
            let parameters = &tool["function"]["parameters"]["properties"];
            for (name, schema) in parameters.as_object().unwrap() {
                assert!(
                    schema["description"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty()),
                    "{} parameter {name} needs a description",
                    tool["function"]["name"]
                );
            }
        }
    }
}
