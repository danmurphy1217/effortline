//! The sport-agnostic read toolset (M1-6): find activities, read one activity, and compute one
//! measure over a selection. Every result is bounded, reports missing values instead of
//! estimating them, and cites the source activities it used. Sport is a parameter, so a new
//! sport needs no new tool.

use crate::fit_import::{timed_duration_ms, ImportedActivity, SourceIdentity, Sport};
use crate::library::{ActivityLibrary, ActivityOverview, DeviceId, LibraryError};

/// Bump this when any measure's rule changes. A test pins the measures to this version.
/// Version 2 times activities by their timer time, which leaves out pauses (2026-11-16).
pub const ANALYSIS_VERSION: u32 = 2;
pub const MAX_FIND_RESULTS: usize = 50;
pub const MAX_READ_SAMPLES: usize = 200;
/// An activity needs this many heart-rate samples before its median heart rate counts.
pub const HEART_RATE_MIN_SAMPLES: usize = 10;

#[derive(Debug)]
pub enum ToolError {
    /// A request field is out of range; the value names the field.
    InvalidRequest(&'static str),
    /// No saved activity has this source ID.
    NotFound,
    Library(LibraryError),
}

impl From<LibraryError> for ToolError {
    fn from(error: LibraryError) -> Self {
        Self::Library(error)
    }
}

/// Which activities a tool looks at. Every bound is optional. Time bounds are Unix
/// milliseconds: `from` is inclusive and `to` is exclusive, both on the activity's start.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActivityFilter {
    pub sport: Option<Sport>,
    pub from_unix_ms: Option<i64>,
    pub to_unix_ms: Option<i64>,
    pub min_distance_m: Option<f64>,
    pub max_distance_m: Option<f64>,
    pub min_duration_seconds: Option<u64>,
    pub max_duration_seconds: Option<u64>,
}

impl ActivityFilter {
    fn validate(&self) -> Result<(), ToolError> {
        if let (Some(from), Some(to)) = (self.from_unix_ms, self.to_unix_ms) {
            if from >= to {
                return Err(ToolError::InvalidRequest("date range"));
            }
        }
        for distance in [self.min_distance_m, self.max_distance_m]
            .into_iter()
            .flatten()
        {
            if !distance.is_finite() || distance < 0.0 {
                return Err(ToolError::InvalidRequest("distance"));
            }
        }
        if let (Some(min), Some(max)) = (self.min_distance_m, self.max_distance_m) {
            if min > max {
                return Err(ToolError::InvalidRequest("distance"));
            }
        }
        if let (Some(min), Some(max)) = (self.min_duration_seconds, self.max_duration_seconds) {
            if min > max {
                return Err(ToolError::InvalidRequest("duration"));
            }
        }
        Ok(())
    }

    fn matches(&self, activity: &ActivityOverview) -> bool {
        let duration = duration_seconds(activity);
        let within = |value: Option<f64>, min: Option<f64>, max: Option<f64>| match value {
            Some(value) => min.is_none_or(|min| value >= min) && max.is_none_or(|max| value <= max),
            None => min.is_none() && max.is_none(),
        };
        self.sport.is_none_or(|sport| activity.sport == sport)
            && self
                .from_unix_ms
                .is_none_or(|from| activity.start_unix_ms >= from)
            && self.to_unix_ms.is_none_or(|to| activity.start_unix_ms < to)
            && within(
                activity.total_distance_m,
                self.min_distance_m,
                self.max_distance_m,
            )
            && self.min_duration_seconds.is_none_or(|min| duration >= min)
            && self.max_duration_seconds.is_none_or(|max| duration <= max)
    }
}

/// One activity as the tools describe it. Coverage is the share of samples with that value.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivityRow {
    pub source_id: String,
    pub sport: Sport,
    pub start_unix_ms: i64,
    pub duration_seconds: u64,
    pub distance_m: Option<f64>,
    pub sample_count: usize,
    pub heart_rate_coverage: f64,
    pub altitude_coverage: f64,
    pub device: Option<DeviceId>,
    /// Seconds per kilometer: the device's average speed when the file records it, otherwise
    /// the duration over the distance.
    pub average_pace_s_per_km: Option<f64>,
}

impl From<&ActivityOverview> for ActivityRow {
    fn from(activity: &ActivityOverview) -> Self {
        let coverage = |count: usize| {
            if activity.sample_count == 0 {
                0.0
            } else {
                count as f64 / activity.sample_count as f64
            }
        };
        Self {
            source_id: source_id(&activity.identity),
            sport: activity.sport,
            start_unix_ms: activity.start_unix_ms,
            duration_seconds: duration_seconds(activity),
            distance_m: activity.total_distance_m,
            sample_count: activity.sample_count,
            heart_rate_coverage: coverage(activity.heart_rate_samples),
            altitude_coverage: coverage(activity.altitude_samples),
            device: activity.device,
            average_pace_s_per_km: average_pace(activity),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FoundActivities {
    /// Newest first, at most the requested limit.
    pub activities: Vec<ActivityRow>,
    /// How many activities matched before the limit.
    pub matching: usize,
    /// When nothing matches in the period, the newest activities before it that match the other
    /// filters, newest first and at most the limit, so a search over too short or too recent a
    /// period still finds the latest ones.
    pub before_period: Vec<ActivityRow>,
}

/// Find saved activities that match a filter, newest first.
pub fn find_activities(
    library: &ActivityLibrary,
    filter: &ActivityFilter,
    limit: usize,
) -> Result<FoundActivities, ToolError> {
    if !(1..=MAX_FIND_RESULTS).contains(&limit) {
        return Err(ToolError::InvalidRequest("limit"));
    }
    filter.validate()?;
    let overviews = library.activity_overviews()?;
    let matching: Vec<&ActivityOverview> = overviews
        .iter()
        .filter(|activity| filter.matches(activity))
        .collect();
    let before_period = match filter.from_unix_ms {
        Some(from) if matching.is_empty() => {
            let outside_period = ActivityFilter {
                from_unix_ms: None,
                to_unix_ms: None,
                ..filter.clone()
            };
            overviews
                .iter()
                .filter(|activity| {
                    activity.start_unix_ms < from && outside_period.matches(activity)
                })
                .take(limit)
                .map(ActivityRow::from)
                .collect()
        }
        _ => Vec::new(),
    };
    Ok(FoundActivities {
        activities: matching
            .iter()
            .take(limit)
            .map(|activity| ActivityRow::from(*activity))
            .collect(),
        matching: matching.len(),
        before_period,
    })
}

/// One observed sample, `offset_seconds` after the activity start. Missing values stay missing.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplePoint {
    pub offset_seconds: f64,
    pub distance_m: Option<f64>,
    pub speed_m_s: Option<f64>,
    pub heart_rate_bpm: Option<u8>,
    pub altitude_m: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ActivityDetail {
    pub activity: ActivityRow,
    /// Evenly spaced samples, including the first and the last, at most the requested count.
    pub samples: Vec<SamplePoint>,
    pub elevation_gain_m: Option<f64>,
    /// The device's average heart rate, or the mean of the samples when the file has none.
    pub heart_rate_bpm: Option<f64>,
}

/// Read one activity, with its samples downsampled to at most `max_samples`.
pub fn read_activity(
    library: &ActivityLibrary,
    source_id: &str,
    max_samples: usize,
) -> Result<ActivityDetail, ToolError> {
    if !(2..=MAX_READ_SAMPLES).contains(&max_samples) {
        return Err(ToolError::InvalidRequest("max_samples"));
    }
    let identity = parse_source_id(source_id).ok_or(ToolError::InvalidRequest("source_id"))?;
    let overview = library
        .activity_overviews()?
        .into_iter()
        .find(|activity| activity.identity == identity)
        .ok_or(ToolError::NotFound)?;
    let activity = load_verified(library, &identity)?;
    let samples = &activity.data.samples;
    let picked: Vec<SamplePoint> = downsample(samples.len(), max_samples)
        .map(|index| {
            let sample = &samples[index];
            SamplePoint {
                offset_seconds: (sample.timestamp_unix_ms - activity.data.start_unix_ms) as f64
                    / 1000.0,
                distance_m: sample.distance_m,
                speed_m_s: sample.speed_m_s,
                heart_rate_bpm: sample.heart_rate_bpm,
                altitude_m: sample.altitude_m,
            }
        })
        .collect();
    Ok(ActivityDetail {
        activity: ActivityRow::from(&overview),
        samples: picked,
        elevation_gain_m: elevation_gain(&activity),
        heart_rate_bpm: heart_rate(&activity),
    })
}

/// The closed list of measures. Each one is computed per activity, then combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    /// Number of selected activities.
    Count,
    /// Sum of recorded distances, in meters.
    TotalDistance,
    /// Sum of durations, in seconds.
    TotalDuration,
    /// Longest recorded distance, in meters.
    LongestDistance,
    /// Longest duration, in seconds.
    LongestDuration,
    /// Median of per-activity average pace, in seconds per kilometer.
    MedianPace,
    /// Median of per-activity heart rate, in beats per minute: the device's average heart rate,
    /// or the mean of the samples when the file has none.
    MedianHeartRate,
    /// Sum of per-activity elevation gain, in meters.
    TotalElevationGain,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MeasureValue {
    /// `None` when no selected activity had the data the measure needs.
    pub value: Option<f64>,
    /// Activities that contributed, cited by source ID, oldest first. A longest measure cites
    /// only the longest activity.
    pub citations: Vec<String>,
    /// For a longest measure, the activity that set it.
    pub longest: Option<ActivityRow>,
    /// Selected activities that had the needed data.
    pub used: usize,
    /// Selected activities that lacked the needed data.
    pub missing: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Computed {
    pub measure: Measure,
    pub selection: MeasureValue,
    pub comparison: Option<MeasureValue>,
    pub analysis_version: u32,
}

/// Compute one measure over a selection, and optionally over a second selection to compare.
pub fn compute(
    library: &ActivityLibrary,
    measure: Measure,
    selection: &ActivityFilter,
    comparison: Option<&ActivityFilter>,
) -> Result<Computed, ToolError> {
    selection.validate()?;
    if let Some(comparison) = comparison {
        comparison.validate()?;
    }
    let overviews = library.activity_overviews()?;
    let value = |filter: &ActivityFilter| -> Result<MeasureValue, ToolError> {
        let mut selected: Vec<&ActivityOverview> = overviews
            .iter()
            .filter(|activity| filter.matches(activity))
            .collect();
        selected.reverse();
        measure_value(library, measure, &selected)
    };
    Ok(Computed {
        measure,
        selection: value(selection)?,
        comparison: comparison.map(value).transpose()?,
        analysis_version: ANALYSIS_VERSION,
    })
}

/// How a split groups a selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grouping {
    Sport,
    Device,
    /// 7-day blocks that end at the selection's end, or at the last selected day.
    Week,
    /// Calendar months in the athlete's time zone.
    Month,
}

/// One group in a split.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroupKey {
    Sport(Sport),
    /// `None` for activities whose file names no device.
    Device(Option<DeviceId>),
    Week {
        from_unix_ms: i64,
    },
    Month {
        year: i64,
        month: u32,
    },
}

/// One group's part of a selection.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupValue {
    pub key: GroupKey,
    pub value: MeasureValue,
    /// This group's percent of the selection's total, for measures that add up (count, totals).
    pub share_percent: Option<f64>,
}

/// The canonical sports in the order a split lists them.
const SPORTS: [Sport; 10] = [
    Sport::Running,
    Sport::Cycling,
    Sport::Swimming,
    Sport::Walking,
    Sport::Hiking,
    Sport::Rowing,
    Sport::CrossCountrySkiing,
    Sport::StrengthTraining,
    Sport::Other,
    Sport::Unknown,
];

/// Compute one measure for each group in a selection that has activities. Sports keep a fixed
/// order, devices their order of first use, and weeks and months run oldest first. `wall_ms`
/// gives the athlete's local clock time, as Unix milliseconds, for a Unix time; the platform
/// adapter supplies it, so months and days follow the athlete's time zone.
pub fn compute_grouped(
    library: &ActivityLibrary,
    measure: Measure,
    selection: &ActivityFilter,
    grouping: Grouping,
    wall_ms: &dyn Fn(i64) -> i64,
) -> Result<Vec<GroupValue>, ToolError> {
    selection.validate()?;
    let overviews = library.activity_overviews()?;
    let mut selected: Vec<&ActivityOverview> = overviews
        .iter()
        .filter(|activity| selection.matches(activity))
        .collect();
    selected.reverse();
    let week_end = selection.to_unix_ms.unwrap_or_else(|| {
        selected
            .last()
            .map(|activity| {
                // The end of that activity's local day.
                let wall = wall_ms(activity.start_unix_ms);
                activity.start_unix_ms + DAY_MS - wall.rem_euclid(DAY_MS)
            })
            .unwrap_or_default()
    });
    let key_of = |activity: &ActivityOverview| match grouping {
        Grouping::Sport => GroupKey::Sport(activity.sport),
        Grouping::Device => GroupKey::Device(activity.device),
        Grouping::Week => GroupKey::Week {
            from_unix_ms: week_end
                - (week_end - activity.start_unix_ms + WEEK_MS - 1).div_euclid(WEEK_MS) * WEEK_MS,
        },
        Grouping::Month => {
            let (year, month) = civil_year_month(wall_ms(activity.start_unix_ms));
            GroupKey::Month { year, month }
        }
    };
    let mut keys: Vec<GroupKey> = Vec::new();
    for activity in &selected {
        let key = key_of(activity);
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    if grouping == Grouping::Sport {
        keys.sort_by_key(|key| match key {
            GroupKey::Sport(sport) => SPORTS.iter().position(|known| known == sport),
            _ => None,
        });
    }
    let mut values = Vec::new();
    for key in keys {
        let in_group: Vec<&ActivityOverview> = selected
            .iter()
            .copied()
            .filter(|activity| key_of(activity) == key)
            .collect();
        values.push(GroupValue {
            key,
            value: measure_value(library, measure, &in_group)?,
            share_percent: None,
        });
    }
    let adds_up = matches!(
        measure,
        Measure::Count
            | Measure::TotalDistance
            | Measure::TotalDuration
            | Measure::TotalElevationGain
    );
    let total: f64 = values.iter().filter_map(|part| part.value.value).sum();
    if adds_up && total > 0.0 {
        for part in &mut values {
            part.share_percent = part.value.value.map(|value| value / total * 100.0);
        }
    }
    Ok(values)
}

/// A selection's value minus a comparison's, and that difference as a percent of the comparison.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Change {
    pub difference: f64,
    pub percent: Option<f64>,
}

/// The change from `before` to `after`, when both have a value.
pub fn change(after: &MeasureValue, before: &MeasureValue) -> Option<Change> {
    let (after, before) = (after.value?, before.value?);
    Some(Change {
        difference: after - before,
        percent: (before != 0.0).then(|| (after - before) / before * 100.0),
    })
}

const DAY_MS: i64 = 86_400_000;

/// The year and month of a millisecond time, read as UTC (proleptic Gregorian).
fn civil_year_month(unix_ms: i64) -> (i64, u32) {
    let z = unix_ms.div_euclid(DAY_MS) + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    (
        year_of_era + era * 400 + i64::from(month <= 2),
        month as u32,
    )
}

pub const MAX_SUMMARY_WEEKS: u32 = 52;
const WEEK_MS: i64 = 7 * 86_400_000;

/// One sport's training in a period. Each measure cites the activities it used.
#[derive(Debug, Clone, PartialEq)]
pub struct SportSummary {
    pub sport: Sport,
    pub activities: usize,
    pub distance: MeasureValue,
    pub duration: MeasureValue,
    pub longest_distance: MeasureValue,
    pub median_pace: MeasureValue,
    pub median_heart_rate: MeasureValue,
    pub elevation_gain: MeasureValue,
}

/// Training volume in one 7-day block.
#[derive(Debug, Clone, PartialEq)]
pub struct WeekVolume {
    pub from_unix_ms: i64,
    pub activities: usize,
    pub distance_m: f64,
    pub duration_seconds: u64,
}

/// One recording device in a period, or activities whose file names none.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceUse {
    pub device: Option<DeviceId>,
    pub first_unix_ms: i64,
    pub last_unix_ms: i64,
    pub activities: usize,
}

/// Training in one period: `from` inclusive, `to` exclusive.
#[derive(Debug, Clone, PartialEq)]
pub struct PeriodSummary {
    pub from_unix_ms: i64,
    pub to_unix_ms: i64,
    /// Sports with activities, in a fixed order.
    pub sports: Vec<SportSummary>,
    /// Oldest first.
    pub weeks: Vec<WeekVolume>,
    /// Source IDs of every activity in the period, oldest first.
    pub citations: Vec<String>,
}

/// Recent training, the same number of weeks before it, and the size of the whole history.
#[derive(Debug, Clone, PartialEq)]
pub struct TrainingSummary {
    pub recent: PeriodSummary,
    pub previous: PeriodSummary,
    /// Recording devices over both periods and every sport, in order of first use. A device
    /// change is about the recordings, so a sport filter does not hide it.
    pub devices: Vec<DeviceUse>,
    pub saved_activities: usize,
    pub first_activity_unix_ms: Option<i64>,
    /// The newest saved activity when the recent weeks have none, so an empty period still
    /// points to the latest training. It is left out otherwise, to keep the result short.
    pub latest_activity: Option<ActivityRow>,
    pub analysis_version: u32,
}

/// Summarize the `weeks` weeks that end before `to_unix_ms` and the same number of weeks before
/// them, so one call can describe recent training and how it changed. `sport` limits it to one
/// sport, including the count of saved activities.
pub fn summarize_training(
    library: &ActivityLibrary,
    to_unix_ms: i64,
    weeks: u32,
    sport: Option<Sport>,
) -> Result<TrainingSummary, ToolError> {
    if !(1..=MAX_SUMMARY_WEEKS).contains(&weeks) {
        return Err(ToolError::InvalidRequest("weeks"));
    }
    let mut overviews = library.activity_overviews()?;
    overviews.reverse();
    let span = i64::from(weeks) * WEEK_MS;
    let devices = device_uses(overviews.iter().filter(|activity| {
        activity.start_unix_ms >= to_unix_ms - 2 * span && activity.start_unix_ms < to_unix_ms
    }));
    overviews.retain(|activity| sport.is_none_or(|sport| activity.sport == sport));
    let recent = period_summary(library, &overviews, to_unix_ms - span, to_unix_ms, weeks)?;
    let previous = period_summary(
        library,
        &overviews,
        to_unix_ms - 2 * span,
        to_unix_ms - span,
        weeks,
    )?;
    let latest_activity = recent
        .citations
        .is_empty()
        .then(|| overviews.last().map(ActivityRow::from))
        .flatten();
    Ok(TrainingSummary {
        recent,
        previous,
        devices,
        saved_activities: overviews.len(),
        first_activity_unix_ms: overviews.first().map(|activity| activity.start_unix_ms),
        latest_activity,
        analysis_version: ANALYSIS_VERSION,
    })
}

/// The most weeks a read of activities gives week by week; a longer range gives totals only, to
/// keep the result small.
pub const MAX_WEEKLY_VOLUME_WEEKS: i64 = 13;
/// How many activities before an empty range a read of activities names.
const BEFORE_RANGE_ACTIVITIES: usize = 5;

/// Activities in one range of time, with totals over every match.
#[derive(Debug, Clone, PartialEq)]
pub struct ActivitiesRead {
    /// Totals by sport, weekly volume when the range is short enough, and the citations.
    pub range: PeriodSummary,
    /// The range of the same length just before, when asked for.
    pub previous: Option<PeriodSummary>,
    /// Recording devices in the range, and in the range before when asked for, over every sport,
    /// in order of first use. A device change is about the recordings, so a sport does not hide it.
    pub devices: Vec<DeviceUse>,
    /// Every match, newest first.
    pub activities: Vec<ActivityRow>,
    /// When nothing matches, the newest matching activities before the range, newest first.
    pub before_range: Vec<ActivityRow>,
    pub analysis_version: u32,
}

/// Read the activities that start in `[from_unix_ms, to_unix_ms)`, of `sport` when given.
pub fn read_activities(
    library: &ActivityLibrary,
    from_unix_ms: i64,
    to_unix_ms: i64,
    sport: Option<Sport>,
    compare_with_previous: bool,
) -> Result<ActivitiesRead, ToolError> {
    if from_unix_ms >= to_unix_ms {
        return Err(ToolError::InvalidRequest("date range"));
    }
    let span = to_unix_ms - from_unix_ms;
    let weeks = if span <= MAX_WEEKLY_VOLUME_WEEKS * WEEK_MS {
        ((span + WEEK_MS - 1) / WEEK_MS) as u32
    } else {
        0
    };
    let mut overviews = library.activity_overviews()?;
    overviews.reverse();
    let devices_from = if compare_with_previous {
        from_unix_ms - span
    } else {
        from_unix_ms
    };
    let devices = device_uses(overviews.iter().filter(|activity| {
        activity.start_unix_ms >= devices_from && activity.start_unix_ms < to_unix_ms
    }));
    overviews.retain(|activity| sport.is_none_or(|sport| activity.sport == sport));
    let range = period_summary(library, &overviews, from_unix_ms, to_unix_ms, weeks)?;
    let previous = compare_with_previous
        .then(|| {
            period_summary(
                library,
                &overviews,
                from_unix_ms - span,
                from_unix_ms,
                weeks,
            )
        })
        .transpose()?;
    let newest_first = overviews.iter().rev();
    let activities: Vec<ActivityRow> = newest_first
        .clone()
        .filter(|activity| {
            activity.start_unix_ms >= from_unix_ms && activity.start_unix_ms < to_unix_ms
        })
        .map(ActivityRow::from)
        .collect();
    let before_range = if activities.is_empty() {
        newest_first
            .filter(|activity| activity.start_unix_ms < from_unix_ms)
            .take(BEFORE_RANGE_ACTIVITIES)
            .map(ActivityRow::from)
            .collect()
    } else {
        Vec::new()
    };
    Ok(ActivitiesRead {
        range,
        previous,
        devices,
        activities,
        before_range,
        analysis_version: ANALYSIS_VERSION,
    })
}

/// How a list of activities is ordered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListOrder {
    Newest,
    /// Most elevation gain first; activities without altitude last.
    MostClimbing,
    /// Longest recorded distance first; activities without distance last.
    Longest,
}

/// One listed activity with its elevation gain.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedActivity {
    pub activity: ActivityRow,
    pub elevation_gain_m: Option<f64>,
}

/// List `activities` in `order`, each with its elevation gain. Ties keep the newest first.
pub fn list_activities(
    library: &ActivityLibrary,
    activities: &[ActivityRow],
    order: ListOrder,
) -> Result<Vec<ListedActivity>, ToolError> {
    let mut listed = activities
        .iter()
        .map(|activity| {
            let identity = parse_source_id(&activity.source_id)
                .ok_or(ToolError::InvalidRequest("source_id"))?;
            Ok(ListedActivity {
                activity: activity.clone(),
                elevation_gain_m: elevation_gain(&load_verified(library, &identity)?),
            })
        })
        .collect::<Result<Vec<_>, ToolError>>()?;
    let descending = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (Some(a), Some(b)) => b.total_cmp(&a),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => std::cmp::Ordering::Equal,
    };
    let newest = |a: &ListedActivity, b: &ListedActivity| {
        b.activity.start_unix_ms.cmp(&a.activity.start_unix_ms)
    };
    listed.sort_by(|a, b| match order {
        ListOrder::Newest => newest(a, b),
        ListOrder::MostClimbing => {
            descending(a.elevation_gain_m, b.elevation_gain_m).then_with(|| newest(a, b))
        }
        ListOrder::Longest => {
            descending(a.activity.distance_m, b.activity.distance_m).then_with(|| newest(a, b))
        }
    });
    Ok(listed)
}

/// Each device's first and last use and its number of activities; `activities` are oldest first.
fn device_uses<'a>(activities: impl Iterator<Item = &'a ActivityOverview>) -> Vec<DeviceUse> {
    let mut devices: Vec<DeviceUse> = Vec::new();
    for activity in activities {
        match devices
            .iter_mut()
            .find(|used| used.device == activity.device)
        {
            Some(used) => {
                used.last_unix_ms = activity.start_unix_ms;
                used.activities += 1;
            }
            None => devices.push(DeviceUse {
                device: activity.device,
                first_unix_ms: activity.start_unix_ms,
                last_unix_ms: activity.start_unix_ms,
                activities: 1,
            }),
        }
    }
    devices
}

/// `overviews` are oldest first.
fn period_summary(
    library: &ActivityLibrary,
    overviews: &[ActivityOverview],
    from_unix_ms: i64,
    to_unix_ms: i64,
    weeks: u32,
) -> Result<PeriodSummary, ToolError> {
    let selected: Vec<&ActivityOverview> = overviews
        .iter()
        .filter(|activity| {
            activity.start_unix_ms >= from_unix_ms && activity.start_unix_ms < to_unix_ms
        })
        .collect();
    let mut sports = Vec::new();
    for sport in SPORTS {
        let of_sport: Vec<&ActivityOverview> = selected
            .iter()
            .copied()
            .filter(|activity| activity.sport == sport)
            .collect();
        if of_sport.is_empty() {
            continue;
        }
        let value = |measure| measure_value(library, measure, &of_sport);
        sports.push(SportSummary {
            sport,
            activities: of_sport.len(),
            distance: value(Measure::TotalDistance)?,
            duration: value(Measure::TotalDuration)?,
            longest_distance: value(Measure::LongestDistance)?,
            median_pace: value(Measure::MedianPace)?,
            median_heart_rate: value(Measure::MedianHeartRate)?,
            elevation_gain: value(Measure::TotalElevationGain)?,
        });
    }
    let weeks = (0..i64::from(weeks))
        .map(|week| {
            let from = from_unix_ms + week * WEEK_MS;
            let in_week: Vec<&&ActivityOverview> = selected
                .iter()
                .filter(|activity| {
                    activity.start_unix_ms >= from && activity.start_unix_ms < from + WEEK_MS
                })
                .collect();
            WeekVolume {
                from_unix_ms: from,
                activities: in_week.len(),
                distance_m: in_week
                    .iter()
                    .filter_map(|activity| activity.total_distance_m)
                    .sum(),
                duration_seconds: in_week
                    .iter()
                    .map(|activity| duration_seconds(activity))
                    .sum(),
            }
        })
        .collect();
    Ok(PeriodSummary {
        from_unix_ms,
        to_unix_ms,
        sports,
        weeks,
        citations: selected
            .iter()
            .map(|activity| source_id(&activity.identity))
            .collect(),
    })
}

fn measure_value(
    library: &ActivityLibrary,
    measure: Measure,
    selected: &[&ActivityOverview],
) -> Result<MeasureValue, ToolError> {
    let mut values = Vec::new();
    let mut citations = Vec::new();
    for overview in selected {
        let per_activity = match measure {
            Measure::Count => Some(1.0),
            Measure::TotalDistance | Measure::LongestDistance => overview.total_distance_m,
            Measure::TotalDuration | Measure::LongestDuration => {
                Some(duration_seconds(overview) as f64)
            }
            Measure::MedianPace => average_pace(overview),
            Measure::MedianHeartRate => heart_rate(&load_verified(library, &overview.identity)?),
            Measure::TotalElevationGain => {
                elevation_gain(&load_verified(library, &overview.identity)?)
            }
        };
        if let Some(value) = per_activity {
            values.push(value);
            citations.push(source_id(&overview.identity));
        }
    }
    let used = values.len();
    let missing = selected.len() - used;
    let mut longest = None;
    if matches!(measure, Measure::LongestDistance | Measure::LongestDuration) {
        let best = values
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map(|(index, _)| index);
        if let Some(index) = best {
            let id = citations.swap_remove(index);
            longest = selected
                .iter()
                .find(|overview| source_id(&overview.identity) == id)
                .map(|overview| ActivityRow::from(*overview));
            citations = vec![id];
        }
    }
    let value = match measure {
        _ if values.is_empty() => None,
        Measure::Count
        | Measure::TotalDistance
        | Measure::TotalDuration
        | Measure::TotalElevationGain => Some(values.iter().sum()),
        Measure::LongestDistance | Measure::LongestDuration => {
            values.iter().copied().reduce(f64::max)
        }
        Measure::MedianPace | Measure::MedianHeartRate => Some(median(values)),
    };
    Ok(MeasureValue {
        value: if measure == Measure::Count {
            Some(selected.len() as f64)
        } else {
            value
        },
        citations,
        missing,
        used,
        longest,
    })
}

/// Load an activity after authenticating its encrypted original, as evidence requires.
fn load_verified(
    library: &ActivityLibrary,
    identity: &SourceIdentity,
) -> Result<ImportedActivity, ToolError> {
    if library.read_original_bytes(identity)?.is_none() {
        return Err(ToolError::NotFound);
    }
    library.find_activity(identity)?.ok_or(ToolError::NotFound)
}

/// Sum of rises between consecutive samples that have altitude. No smoothing.
/// A climb counts only once it rises more than this above its low point, so altitude noise from
/// a barometer or GPS does not add up. Of the thresholds tried on real files, 2 m came closest to
/// devices' own total ascent.
const CLIMB_THRESHOLD_M: f64 = 2.0;

/// Elevation gain: the device's own total ascent when the file records it, as the watch and the
/// provider show it (D18). Otherwise, the climbs in the altitude samples.
fn elevation_gain(activity: &ImportedActivity) -> Option<f64> {
    if let Some(ascent) = activity.data.total_ascent_m {
        return Some(ascent);
    }
    computed_elevation_gain(activity)
}

/// The fallback for elevation gain when the file has no total ascent: the climbs in the altitude
/// samples, counting only climbs of more than `CLIMB_THRESHOLD_M`. Public so the metric check can
/// measure it against devices' own values.
pub fn computed_elevation_gain(activity: &ImportedActivity) -> Option<f64> {
    let altitudes: Vec<f64> = activity
        .data
        .samples
        .iter()
        .filter_map(|sample| sample.altitude_m)
        .collect();
    (altitudes.len() >= 2).then(|| climbs(&altitudes))
}

/// The sum of the climbs in `altitudes`. A climb ends when the altitude falls more than
/// `CLIMB_THRESHOLD_M` below its high point; a smaller dip does not end it.
fn climbs(altitudes: &[f64]) -> f64 {
    let (mut low, mut high, mut gain) = (altitudes[0], altitudes[0], 0.0);
    for &altitude in &altitudes[1..] {
        if altitude > high {
            high = altitude;
        } else if high - altitude > CLIMB_THRESHOLD_M || altitude < low {
            if high - low > CLIMB_THRESHOLD_M {
                gain += high - low;
            }
            (low, high) = (altitude, altitude);
        }
    }
    if high - low > CLIMB_THRESHOLD_M {
        gain += high - low;
    }
    gain
}

/// Heart rate for one activity: the device's average when the file records it (D18), otherwise
/// the median of the samples.
fn heart_rate(activity: &ImportedActivity) -> Option<f64> {
    if let Some(average) = activity.data.avg_heart_rate_bpm.filter(|bpm| *bpm > 0.0) {
        return Some(average);
    }
    computed_heart_rate(activity)
}

/// The fallback for heart rate when the file has no average: the mean of the samples, which came
/// within 1 bpm of devices' own averages on real files, where the median did not. Public so the
/// metric check can measure it against devices' own values.
pub fn computed_heart_rate(activity: &ImportedActivity) -> Option<f64> {
    let rates: Vec<f64> = activity
        .data
        .samples
        .iter()
        .filter_map(|sample| sample.heart_rate_bpm.map(f64::from))
        .collect();
    (rates.len() >= HEART_RATE_MIN_SAMPLES).then(|| rates.iter().sum::<f64>() / rates.len() as f64)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[middle - 1] + values[middle]) / 2.0
    } else {
        values[middle]
    }
}

/// Indexes of `max` evenly spaced items out of `len`, always including the first and the last.
fn downsample(len: usize, max: usize) -> impl Iterator<Item = usize> {
    let count = len.min(max);
    (0..count).map(move |step| {
        if count <= 1 {
            0
        } else {
            step * (len - 1) / (count - 1)
        }
    })
}

fn duration_seconds(activity: &ActivityOverview) -> u64 {
    (timed_duration_ms(
        activity.start_unix_ms,
        activity.end_unix_ms,
        activity.timer_seconds.or(activity.elapsed_seconds),
    ) / 1000) as u64
}

/// Average pace in seconds per kilometer: the device's average speed when the file records it
/// (D18), otherwise the duration over the distance.
fn average_pace(activity: &ActivityOverview) -> Option<f64> {
    if let Some(speed) = activity.avg_speed_m_s.filter(|speed| *speed > 0.0) {
        return Some(1000.0 / speed);
    }
    computed_pace(activity)
}

/// The fallback for average pace when the file has no average speed: the duration over the
/// distance. Public so the metric check can measure it against devices' own values.
pub fn computed_pace(activity: &ActivityOverview) -> Option<f64> {
    let duration = duration_seconds(activity);
    activity
        .total_distance_m
        .filter(|distance| *distance > 0.0 && duration > 0)
        .map(|distance| duration as f64 / (distance / 1000.0))
}

/// The lowercase hex SHA-256 of the source bytes, as citations write it.
pub fn source_id(identity: &SourceIdentity) -> String {
    identity
        .sha256
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn parse_source_id(text: &str) -> Option<SourceIdentity> {
    if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut sha256 = [0; 32];
    for (index, byte) in sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(SourceIdentity { sha256 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn climbs_ignore_altitude_noise_and_count_each_real_climb() {
        let noise = [100.0, 100.6, 100.1, 100.9, 100.3, 101.2, 100.4];
        assert_eq!(climbs(&noise), 0.0, "rises under 2 m are noise");
        // A 20 m climb with a 2 m dip, a 10 m descent, then a 15 m climb.
        let hills = [100.0, 110.0, 108.0, 120.0, 110.0, 125.0];
        assert_eq!(climbs(&hills), 20.0 + 15.0);
        let steady = [100.0, 102.0, 104.0, 106.0, 104.0, 102.0, 100.0];
        assert_eq!(
            climbs(&steady),
            6.0,
            "a steady climb counts whole, as the sum of its rises"
        );
    }
}
